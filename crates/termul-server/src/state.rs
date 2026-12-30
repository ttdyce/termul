use crate::inspector::{InspectTarget, ProcessInspection};
use crate::vt::{maybe_malloc_trim, VtSplit};
use anyhow::Result;
use ccore::pty::{spawn_shell_pty, PtyEvent, PtyHandle};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use termul_core::{
    compute_tab_title, compute_tab_title_with_options, now_unix_secs, parse_ssh_argv, Axis,
    BlueprintNode, Config, ExtractResult, FavoriteBlueprint, FavoriteId, HydrateStrategy,
    LayoutPreset, PtyId, Rect, RemoveResult, SplitId, SplitLeaf, SplitNode, Tab, TabId,
    TabLifecycle, Window, WindowId,
};
use termul_proto::{
    ArchivedTabSummary, CommandAction, FavoriteSummary, GlobalSearchHit, NoticeLevel, PreviewNode,
    ServerMsg, SplitLayoutInfo, TabSummary, UiSnapshot, WindowSummary, PROTOCOL_VERSION,
};
use termul_store::Store;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

#[derive(Debug)]
pub enum DaemonEvent {
    ClientMsg {
        client_id: u64,
        msg: termul_proto::ClientMsg,
    },
    ClientDisconnected {
        client_id: u64,
    },
    InspectionResult {
        split_id: SplitId,
        pty_id: PtyId,
        inspection: ProcessInspection,
    },
    ShutdownRequested,
}

pub struct LiveSplit {
    pub vt: VtSplit,
    pub pty: Option<PtyHandle>,
    pub pty_id: PtyId,
    pub dirty: bool,
    pub force_full: bool,
    pub has_fg_process: bool,
    pub last_output: std::time::Instant,
    pub last_inspected_fg_pgid: Option<i32>,
    pub last_inspected_at: Option<std::time::Instant>,
    pub inspect_dirty: bool,
    pub checkpoint_dirty: bool,
}

pub struct ClientSession {
    pub id: u64,
    pub window_id: Option<WindowId>,
    pub cols: u16,
    pub rows: u16,
    pub tx: mpsc::Sender<ServerMsg>,
    pub interactive: bool,
    pub needs_full_sync: bool,
    pub needs_state_delta: bool,
}

pub struct ServerState {
    pub windows: HashMap<WindowId, Window>,
    pub window_order: Vec<WindowId>,
    pub tabs: HashMap<TabId, Tab>,
    pub tab_window: HashMap<TabId, WindowId>,
    pub favorites: HashMap<FavoriteId, FavoriteBlueprint>,
    pub favorite_order: Vec<FavoriteId>,
    pub live_splits: HashMap<SplitId, LiveSplit>,
    pub clients: HashMap<u64, ClientSession>,
    pub store: Store,
    pub config: Config,
    pub ssh_hosts: Vec<String>,
    pub pty_event_tx: mpsc::Sender<PtyEvent>,
    pub shutdown_requested: bool,
    pub pending_archive_secs: Option<u64>,
    previous_tab: HashMap<WindowId, TabId>,
    previous_split: HashMap<TabId, SplitId>,
    tab_layout_preset: HashMap<TabId, LayoutPreset>,
    sync_typing_tabs: HashSet<TabId>,
    tab_focus_seq: HashMap<TabId, u64>,
    focus_seq_counter: u64,
    previous_window: HashMap<u64, WindowId>,
    last_window: Option<WindowId>,
    split_tab: HashMap<SplitId, TabId>,
    last_activity: std::time::Instant,
    next_pty_id: u64,
    next_client_id: u64,
}

impl ServerState {
    pub fn new(
        store: Store,
        config: Config,
        pty_event_tx: mpsc::Sender<PtyEvent>,
    ) -> Result<Self> {
        let ssh_hosts = if config.ssh.index_ssh_config_in_switcher {
            ccore::ssh_config::list_ssh_host_aliases()
        } else {
            Vec::new()
        };

        if let Some(ret_secs) = config.archive.retention_secs() {
            let _ = store.sweep_expired_cold_archives(ret_secs as i64);
        }

        let mut state = Self {
            windows: HashMap::new(),
            window_order: Vec::new(),
            tabs: HashMap::new(),
            tab_window: HashMap::new(),
            favorites: HashMap::new(),
            favorite_order: Vec::new(),
            live_splits: HashMap::new(),
            clients: HashMap::new(),
            store,
            config,
            ssh_hosts,
            pty_event_tx,
            shutdown_requested: false,
            pending_archive_secs: None,
            previous_tab: HashMap::new(),
            previous_split: HashMap::new(),
            tab_layout_preset: HashMap::new(),
            sync_typing_tabs: HashSet::new(),
            tab_focus_seq: HashMap::new(),
            focus_seq_counter: 0,
            previous_window: HashMap::new(),
            last_window: None,
            split_tab: HashMap::new(),
            last_activity: std::time::Instant::now(),
            next_pty_id: 1,
            next_client_id: 1,
        };

        state.restore_from_store()?;
        Ok(state)
    }

    fn alloc_pty_id(&mut self) -> PtyId {
        let id = PtyId(self.next_pty_id);
        self.next_pty_id += 1;
        id
    }

    pub fn alloc_client_id(&mut self) -> u64 {
        let id = self.next_client_id;
        self.next_client_id += 1;
        id
    }

    fn default_cwd() -> PathBuf {
        ccore::host_info::current_working_dir_or_home()
    }

    fn restore_from_store(&mut self) -> Result<()> {
        let persisted = self.store.load_all()?;

        // Always restore saved favorite blueprints regardless of `restore_on_reboot`.
        for fav in persisted.favorites {
            self.favorite_order.push(fav.id.clone());
            self.favorites.insert(fav.id.clone(), fav);
        }

        if self.config.persistence.restore_on_reboot && !persisted.windows.is_empty() {
            let now = now_unix_secs();
            let mut demoted_tabs: Vec<(WindowId, Tab)> = Vec::new();

            for win in persisted.windows {
                self.window_order.push(win.id.clone());
                self.windows.insert(win.id.clone(), win);
            }
            for (win_id, mut tab) in persisted.tabs {
                // No PTY survives a daemon restart/reboot: demote persisted WarmArchived tabs
                // to ColdArchived and clear stale live SSH metadata on cold-demoted tabs.
                let was_warm = matches!(tab.lifecycle, TabLifecycle::WarmArchived { .. });
                if let TabLifecycle::WarmArchived { archived_at } = tab.lifecycle {
                    tab.lifecycle = TabLifecycle::ColdArchived { archived_at };
                }

                // Refresh active tab focus timestamps so post-reboot startup does not
                // immediately auto-archive restored active tabs before the user attaches.
                if tab.lifecycle == TabLifecycle::Active {
                    tab.last_focused_at = now;
                }

                if !tab.root.contains_leaf(&tab.focused_split) {
                    tab.focused_split = tab.root.first_leaf_id();
                }

                for leaf in tab.root.leaves_mut() {
                    if self.config.ssh.reconnect_prompt_on_reboot {
                        if let Some(ref ssh) = leaf.ssh {
                            leaf.pending_reconnect_cmd = Some(ssh.raw_command.clone());
                        }
                    } else if was_warm {
                        leaf.ssh = None;
                    }
                    leaf.pty_id = None;
                }

                if was_warm {
                    demoted_tabs.push((win_id.clone(), tab.clone()));
                }
                self.tab_window.insert(tab.id.clone(), win_id);
                self.tabs.insert(tab.id.clone(), tab);
            }

            // Persist Warm -> Cold reboot demotions back to SQLite.
            for (win_id, tab) in &demoted_tabs {
                if let Err(err) = self.store.upsert_tab_and_splits(win_id, tab, 0) {
                    warn!(tab = %tab.id, "failed to persist reboot warm->cold demotion: {err}");
                }
            }

            // Enforce pinned prefix on restored windows and normalize empty active_tab.
            let tabs_ref = &self.tabs;
            for win in self.windows.values_mut() {
                win.enforce_pinned_prefix(|tid| tabs_ref.get(tid).is_some_and(|t| t.pinned));
                if win.tabs.is_empty() {
                    win.active_tab = TabId::from("");
                } else if win.active_tab.as_str().is_empty() || !win.tabs.contains(&win.active_tab) {
                    win.active_tab = win.tabs[0].clone();
                }
            }
            let restored_active: Vec<TabId> = self
                .windows
                .values()
                .filter(|w| !w.active_tab.as_str().is_empty())
                .map(|w| w.active_tab.clone())
                .collect();
            for tid in restored_active {
                self.touch_tab_mru(&tid);
            }

            if self.config.persistence.hydrate_strategy == HydrateStrategy::Eager {
                let active_ids: Vec<(WindowId, TabId)> = self
                    .windows
                    .values()
                    .filter(|w| !w.active_tab.as_str().is_empty())
                    .map(|w| (w.id.clone(), w.active_tab.clone()))
                    .collect();
                for (_wid, tid) in active_ids {
                    self.ensure_tab_hydrated(&tid, Rect::new(0, 0, 80, 24));
                }
            }
            info!(
                windows = self.windows.len(),
                tabs = self.tabs.len(),
                favorites = self.favorites.len(),
                "restored state from SQLite"
            );
            return Ok(());
        }

        // Fresh state (either empty DB or `restore_on_reboot = false`):
        // clear any stale windows/tabs while preserving favorites so `UNIQUE(windows.name)`
        // never conflicts on `"main"`.
        if !self.config.persistence.restore_on_reboot {
            self.store.clear_windows_and_tabs()?;
        }

        let win_id = WindowId::new();
        let tab = Self::create_new_tab_model(None, Self::default_cwd());
        let tab_id = tab.id.clone();

        let win = Window {
            id: win_id.clone(),
            name: "main".to_string(),
            active_tab: tab_id.clone(),
            tabs: vec![tab_id.clone()],
        };

        self.window_order.push(win_id.clone());
        self.windows.insert(win_id.clone(), win.clone());
        self.tab_window.insert(tab_id.clone(), win_id.clone());
        self.tabs.insert(tab_id.clone(), tab.clone());
        self.touch_tab_mru(&tab_id);

        self.store.upsert_window(&win, 0)?;
        self.store.upsert_tab_and_splits(&win_id, &tab, 0)?;
        self.ensure_tab_hydrated(&tab_id, Rect::new(0, 0, 80, 24));
        Ok(())
    }

    fn create_new_tab_model(title: Option<String>, cwd: PathBuf) -> Tab {
        let now = now_unix_secs();
        let split_id = SplitId::new();
        let leaf = SplitLeaf::new(split_id.clone(), cwd);
        Tab {
            id: TabId::new(),
            title_override: title,
            pinned: false,
            favorite_id: None,
            lifecycle: TabLifecycle::Active,
            root: SplitNode::Leaf(leaf),
            focused_split: split_id,
            zoomed_split: None,
            last_focused_at: now,
            last_output_at: now,
        }
    }

    pub fn content_area(&self, cols: u16, rows: u16) -> Rect {
        self.config.layout_rects(cols, rows).1
    }

    /// Computes active split rects for a tab given outer terminal dimensions.
    pub fn tab_layout_for_size(
        &self,
        tab: &Tab,
        cols: u16,
        rows: u16,
    ) -> (Vec<(SplitId, Rect)>, Vec<termul_core::BorderSegment>) {
        let area = self.content_area(cols, rows);
        if let Some(ref zoomed) = tab.zoomed_split {
            if tab.root.contains_leaf(zoomed) {
                return (vec![(zoomed.clone(), area)], Vec::new());
            }
        }
        tab.root.compute_layout(area)
    }

    /// Ensures every split in `tab_id` has a live VT + PTY hydrated from SQLite if saved.
    pub fn ensure_tab_hydrated(&mut self, tab_id: &TabId, area: Rect) {
        let Some(tab) = self.tabs.get(tab_id).cloned() else {
            return;
        };
        let (rects, _) = if let Some(ref zoomed) = tab.zoomed_split {
            if tab.root.contains_leaf(zoomed) {
                (vec![(zoomed.clone(), area)], Vec::new())
            } else {
                tab.root.compute_layout(area)
            }
        } else {
            tab.root.compute_layout(area)
        };

        let rect_map: HashMap<SplitId, Rect> = rects.into_iter().collect();
        let leaves: Vec<SplitLeaf> = tab.root.leaves().into_iter().cloned().collect();

        for leaf in leaves {
            if self
                .live_splits
                .get(&leaf.id)
                .is_some_and(|ls| ls.pty.is_some())
            {
                continue;
            }
            let rect = rect_map
                .get(&leaf.id)
                .copied()
                .unwrap_or_else(|| Rect::new(0, 0, 80, 24));
            self.spawn_split_pty(&leaf.id, &leaf.cwd, None, rect.width, rect.height, true);
        }
    }

    fn spawn_split_pty(
        &mut self,
        split_id: &SplitId,
        cwd: &std::path::Path,
        command: Option<&[String]>,
        cols: u16,
        rows: u16,
        try_hydrate_scrollback: bool,
    ) {
        let mut vt = VtSplit::new(cols, rows, self.config.archive.scrollback_lines);
        if try_hydrate_scrollback {
            if let Ok(Some(snap)) = self.store.load_split_scrollback(split_id) {
                vt.hydrate_scrollback(&snap);
            }
        }

        let pty_id = self.alloc_pty_id();
        let now = std::time::Instant::now();
        match spawn_shell_pty(
            cwd,
            self.config.default_shell.as_deref(),
            cols,
            rows,
            split_id.as_str(),
            pty_id.0,
            self.pty_event_tx.clone(),
        ) {
            Ok(pty) => {
                if let Some(tab_id) = self.find_tab_by_split_cached(split_id) {
                    if let Some(tab) = self.tabs.get_mut(&tab_id) {
                        if let Some(leaf) = tab.root.leaf_mut(split_id) {
                            leaf.pty_id = Some(pty_id);
                        }
                    }
                }

                self.live_splits.insert(
                    split_id.clone(),
                    LiveSplit {
                        vt,
                        pty: Some(pty),
                        pty_id,
                        dirty: true,
                        force_full: true,
                        has_fg_process: false,
                        last_output: now,
                        last_inspected_fg_pgid: None,
                        last_inspected_at: None,
                        inspect_dirty: true,
                        checkpoint_dirty: true,
                    },
                );
                if let Some(parts) = command {
                    self.write_command_to_pty(split_id, parts);
                }
            }
            Err(err) => {
                error!(split = %split_id, "failed to spawn PTY: {err}");
                self.live_splits.insert(
                    split_id.clone(),
                    LiveSplit {
                        vt,
                        pty: None,
                        pty_id,
                        dirty: true,
                        force_full: true,
                        has_fg_process: false,
                        last_output: now,
                        last_inspected_fg_pgid: None,
                        last_inspected_at: None,
                        inspect_dirty: false,
                        checkpoint_dirty: true,
                    },
                );
            }
        }
    }

    fn write_command_to_pty(&mut self, split_id: &SplitId, cmd_parts: &[String]) {
        if cmd_parts.is_empty() {
            return;
        }
        if let Some(live) = self.live_splits.get(split_id) {
            if let Some(ref pty) = live.pty {
                let _ = pty.write_shell_command(cmd_parts);
            }
        }
    }

    fn find_tab_by_split(&self, split_id: &SplitId) -> Option<TabId> {
        if let Some(tid) = self.split_tab.get(split_id) {
            if self
                .tabs
                .get(tid)
                .is_some_and(|t| t.root.contains_leaf(split_id))
            {
                return Some(tid.clone());
            }
        }
        self.tabs
            .values()
            .find(|t| t.root.contains_leaf(split_id))
            .map(|t| t.id.clone())
    }

    fn find_tab_by_split_cached(&mut self, split_id: &SplitId) -> Option<TabId> {
        if let Some(tid) = self.split_tab.get(split_id) {
            if self
                .tabs
                .get(tid)
                .is_some_and(|t| t.root.contains_leaf(split_id))
            {
                return Some(tid.clone());
            }
            self.split_tab.remove(split_id);
        }
        let found = self
            .tabs
            .values()
            .find(|t| t.root.contains_leaf(split_id))
            .map(|t| t.id.clone());
        if let Some(ref tid) = found {
            self.split_tab.insert(split_id.clone(), tid.clone());
        }
        found
    }

    pub fn has_recent_activity(&self, window: std::time::Duration) -> bool {
        self.last_activity.elapsed() < window
    }

    fn resolve_window_id(
        &self,
        target: Option<&str>,
        fallback: &WindowId,
    ) -> std::result::Result<WindowId, String> {
        if let Some(raw) = target {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("window name cannot be empty".to_string());
            }
            if let Some(win) = self
                .windows
                .values()
                .find(|w| w.name == trimmed || w.id.as_str() == trimmed)
            {
                return Ok(win.id.clone());
            }
            return Err(format!("window '{trimmed}' not found"));
        }
        if self.windows.contains_key(fallback) {
            Ok(fallback.clone())
        } else {
            Err("active window not found".to_string())
        }
    }

    fn touch_tab_mru(&mut self, tab_id: &TabId) {
        if tab_id.as_str().is_empty() {
            return;
        }
        self.focus_seq_counter += 1;
        self.tab_focus_seq
            .insert(tab_id.clone(), self.focus_seq_counter);
    }

    fn record_active_tab_change(&mut self, win_id: &WindowId, new_tab: &TabId) {
        if let Some(old_tab) = self.windows.get(win_id).map(|w| w.active_tab.clone()) {
            if !old_tab.as_str().is_empty() && &old_tab != new_tab {
                self.previous_tab.insert(win_id.clone(), old_tab);
            }
        }
        self.touch_tab_mru(new_tab);
    }

    fn pick_next_active_tab_after_removal(
        &self,
        win_id: &WindowId,
        removed_tab: &TabId,
        removed_idx: Option<usize>,
    ) -> Option<TabId> {
        let win = self.windows.get(win_id)?;
        if win.tabs.is_empty() {
            return None;
        }
        if let Some(prev) = self.previous_tab.get(win_id) {
            if prev != removed_tab && win.tabs.contains(prev) {
                return Some(prev.clone());
            }
        }
        let mru = win
            .tabs
            .iter()
            .filter(|tid| *tid != removed_tab)
            .map(|tid| {
                let seq = self.tab_focus_seq.get(tid).copied().unwrap_or(0);
                let ts = self.tabs.get(tid).map_or(0, |t| t.last_focused_at);
                (tid, seq, ts)
            })
            .max_by_key(|(_, seq, ts)| (*seq, *ts));
        if let Some((tid, seq, ts)) = mru {
            if seq > 0 || ts > 0 {
                return Some(tid.clone());
            }
        }
        let fallback_idx = removed_idx.map_or(0, |i| i.min(win.tabs.len() - 1));
        Some(win.tabs[fallback_idx].clone())
    }

    fn clear_stale_previous_tab(
        &mut self,
        win_id: &WindowId,
        removed_tab: &TabId,
        next_active: Option<&TabId>,
    ) {
        if let Some(prev) = self.previous_tab.get(win_id) {
            if prev == removed_tab || next_active == Some(prev) {
                self.previous_tab.remove(win_id);
            }
        }
    }

    fn record_split_focus_change(&mut self, tab_id: &TabId, new_split: &SplitId) {
        if let Some(old_split) = self.tabs.get(tab_id).map(|t| t.focused_split.clone()) {
            if !old_split.as_str().is_empty() && &old_split != new_split {
                self.previous_split.insert(tab_id.clone(), old_split);
            }
        }
    }

    fn record_window_switch(&mut self, client_id: u64, old_win: &WindowId, new_win: &WindowId) {
        if old_win != new_win && self.windows.contains_key(old_win) {
            self.previous_window.insert(client_id, old_win.clone());
            self.last_window = Some(old_win.clone());
        }
    }

    fn broadcast_config_updated(&mut self) {
        let client_ids: Vec<u64> = self
            .clients
            .values()
            .filter(|c| c.interactive)
            .map(|c| c.id)
            .collect();
        for cid in client_ids {
            self.try_send_to_client(
                cid,
                ServerMsg::ConfigUpdated {
                    config: Box::new(self.config.clone()),
                    ssh_hosts: self.ssh_hosts.clone(),
                },
            );
        }
    }

    fn switch_window_and_hydrate(
        &mut self,
        client_id: Option<u64>,
        source_win_id: &WindowId,
        target_win_id: &WindowId,
        cols: u16,
        rows: u16,
        is_oneshot: bool,
    ) {
        if let Some(cid) = client_id.filter(|_| !is_oneshot) {
            let old_win = self.clients.get(&cid).and_then(|c| c.window_id.clone());
            if let Some(client) = self.clients.get_mut(&cid) {
                client.window_id = Some(target_win_id.clone());
            }
            if let Some(prev) = old_win {
                self.record_window_switch(cid, &prev, target_win_id);
            }
            let area = self.content_area(cols, rows);
            if let Some(active_tab) = self
                .windows
                .get(target_win_id)
                .map(|w| w.active_tab.clone())
            {
                if !active_tab.as_str().is_empty() {
                    self.ensure_tab_hydrated(&active_tab, area);
                    self.resize_tab_splits(&active_tab, cols, rows);
                    self.mark_tab_full_redraw(&active_tab);
                }
            }
            return;
        }

        if is_oneshot {
            let migrated: Vec<(u64, u16, u16)> = self
                .clients
                .values()
                .filter(|c| c.interactive && c.window_id.as_ref() == Some(source_win_id))
                .map(|c| (c.id, c.cols, c.rows))
                .collect();
            for (cid, c_cols, c_rows) in migrated {
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.window_id = Some(target_win_id.clone());
                }
                self.record_window_switch(cid, source_win_id, target_win_id);
                if let Some(active_tab) = self
                    .windows
                    .get(target_win_id)
                    .map(|w| w.active_tab.clone())
                {
                    if !active_tab.as_str().is_empty() {
                        let area = self.content_area(c_cols, c_rows);
                        self.ensure_tab_hydrated(&active_tab, area);
                        self.resize_tab_splits(&active_tab, c_cols, c_rows);
                        self.mark_tab_full_redraw(&active_tab);
                    }
                }
            }
            if source_win_id != target_win_id && self.windows.contains_key(source_win_id) {
                self.last_window = Some(source_win_id.clone());
            }
        }
    }

    fn resolve_or_create_window(&mut self, name_opt: Option<&str>) -> WindowId {
        if let Some(name) = name_opt {
            if let Some(win) = self.windows.values().find(|w| w.name == name) {
                return win.id.clone();
            }
            // Create named window
            let win_id = WindowId::new();
            let tab = Self::create_new_tab_model(None, Self::default_cwd());
            let tab_id = tab.id.clone();
            let win = Window {
                id: win_id.clone(),
                name: name.to_string(),
                active_tab: tab_id.clone(),
                tabs: vec![tab_id.clone()],
            };
            let pos = self.window_order.len();
            self.window_order.push(win_id.clone());
            self.windows.insert(win_id.clone(), win.clone());
            self.tab_window.insert(tab_id.clone(), win_id.clone());
            self.tabs.insert(tab_id.clone(), tab.clone());
            let _ = self.store.upsert_window(&win, pos);
            let _ = self.store.upsert_tab_and_splits(&win_id, &tab, 0);
            self.ensure_tab_hydrated(&tab_id, Rect::new(0, 0, 80, 24));
            return win_id;
        }
        if let Some(first_id) = self.window_order.first() {
            return first_id.clone();
        }
        self.resolve_or_create_window(Some("main"))
    }

    /// Removes `target_id` and its tabs/PTYs, migrating clients to an adjacent window if any remain.
    fn remove_window_and_cleanup(&mut self, target_id: &WindowId) -> Option<WindowId> {
        let idx = self
            .window_order
            .iter()
            .position(|id| id == target_id)
            .unwrap_or(0);

        let window_tabs: Vec<TabId> = self
            .tab_window
            .iter()
            .filter(|(_, wid)| *wid == target_id)
            .map(|(tid, _)| tid.clone())
            .collect();
        for tid in window_tabs {
            self.tab_window.remove(&tid);
            self.tab_focus_seq.remove(&tid);
            self.sync_typing_tabs.remove(&tid);
            if let Some(tab) = self.tabs.remove(&tid) {
                for leaf in tab.root.leaves() {
                    if let Some(ls) = self.live_splits.remove(&leaf.id) {
                        if let Some(pty) = ls.pty {
                            pty.send_sighup();
                        }
                    }
                }
            }
            let _ = self.store.delete_tab(&tid);
        }

        self.windows.remove(target_id);
        self.window_order.retain(|id| id != target_id);
        self.previous_tab.remove(target_id);
        self.previous_window.retain(|_, wid| wid != target_id);
        if self.last_window.as_ref() == Some(target_id) {
            self.last_window = None;
        }
        let _ = self.store.delete_window(target_id);
        for (pos, wid) in self.window_order.iter().enumerate() {
            if let Some(w) = self.windows.get(wid) {
                let _ = self.store.upsert_window(w, pos);
            }
        }

        if self.window_order.is_empty() {
            return None;
        }
        let fallback_win_id = self.window_order[idx.min(self.window_order.len() - 1)].clone();

        let migrated_clients: Vec<(u64, u16, u16)> = self
            .clients
            .values()
            .filter(|c| c.window_id.as_ref() == Some(target_id))
            .map(|c| (c.id, c.cols, c.rows))
            .collect();
        for (cid, c_cols, c_rows) in migrated_clients {
            if let Some(c) = self.clients.get_mut(&cid) {
                c.window_id = Some(fallback_win_id.clone());
            }
            if let Some(active_tab) = self
                .windows
                .get(&fallback_win_id)
                .map(|w| w.active_tab.clone())
            {
                if !active_tab.as_str().is_empty() {
                    let area = self.content_area(c_cols, c_rows);
                    self.ensure_tab_hydrated(&active_tab, area);
                    self.resize_tab_splits(&active_tab, c_cols, c_rows);
                    self.mark_tab_full_redraw(&active_tab);
                }
            }
        }

        Some(fallback_win_id)
    }

    async fn close_empty_window(&mut self, target_id: &WindowId) {
        if self.remove_window_and_cleanup(target_id).is_some() {
            self.broadcast_all_windows().await;
            return;
        }

        // Last window closed: detach interactive clients cleanly and stop the daemon.
        let interactive_ids: Vec<u64> = self
            .clients
            .values()
            .filter(|c| c.interactive)
            .map(|c| c.id)
            .collect();
        for cid in interactive_ids {
            if let Some(client) = self.clients.remove(&cid) {
                let _ = client.tx.try_send(ServerMsg::Detached);
            }
        }
        self.shutdown_requested = true;
    }

    async fn apply_tab_bar_layout_change(&mut self) {
        let win_ids = self.window_order.clone();
        for wid in win_ids {
            let Some(active_tab) = self.windows.get(&wid).map(|w| w.active_tab.clone()) else {
                continue;
            };
            if active_tab.as_str().is_empty() {
                continue;
            }
            let (cols, rows) = self.window_dimensions(&wid);
            self.resize_tab_splits(&active_tab, cols, rows);
            self.mark_tab_full_redraw(&active_tab);
        }
    }

    fn input_target_splits(&self, split_id: &SplitId) -> (Option<TabId>, Vec<SplitId>) {
        let tab_id = self.find_tab_by_split(split_id);
        if let Some(ref tid) = tab_id {
            if self.sync_typing_tabs.contains(tid) {
                if let Some(tab) = self.tabs.get(tid) {
                    let ids: Vec<SplitId> = tab.root.leaves().into_iter().map(|l| l.id.clone()).collect();
                    if !ids.is_empty() {
                        return (tab_id, ids);
                    }
                }
            }
        }
        (tab_id, vec![split_id.clone()])
    }

    fn run_global_search(&mut self, client_id: u64, query: &str) -> Vec<GlobalSearchHit> {
        const MAX_GLOBAL_HITS: usize = 200;
        const MAX_HITS_PER_SPLIT: usize = 15;

        if query.is_empty() {
            return Vec::new();
        }
        let cur_win_id = self
            .clients
            .get(&client_id)
            .and_then(|c| c.window_id.clone())
            .filter(|wid| self.windows.contains_key(wid))
            .unwrap_or_else(|| self.preferred_oneshot_target().0);

        let mut ordered_wins: Vec<WindowId> = Vec::with_capacity(self.window_order.len());
        ordered_wins.push(cur_win_id.clone());
        for wid in &self.window_order {
            if wid != &cur_win_id {
                ordered_wins.push(wid.clone());
            }
        }

        let mut hits = Vec::new();
        let use_pane_title = self.config.use_pane_title;

        'wins: for wid in ordered_wins {
            let Some(win) = self.windows.get(&wid) else {
                continue;
            };
            let is_current_window = wid == cur_win_id;
            let window_name = win.name.clone();
            let tab_ids: Vec<TabId> = win.tabs.clone();
            for (t_idx, tid) in tab_ids.into_iter().enumerate() {
                let Some(tab) = self.tabs.get(&tid) else {
                    continue;
                };
                if tab.is_archived() {
                    continue;
                }
                let leaves = tab.root.leaves();
                let split_count = leaves.len();
                let focused_leaf = tab
                    .root
                    .leaf(&tab.focused_split)
                    .or_else(|| leaves.first().copied());
                let tab_title = focused_leaf
                    .map(|l| compute_tab_title_with_options(tab, l, use_pane_title))
                    .unwrap_or_else(|| "tab".to_string());
                let leaf_ids: Vec<SplitId> = leaves.into_iter().map(|l| l.id.clone()).collect();
                for (s_idx, sid) in leaf_ids.into_iter().enumerate() {
                    let remaining = MAX_GLOBAL_HITS.saturating_sub(hits.len());
                    if remaining == 0 {
                        break 'wins;
                    }
                    let cap = MAX_HITS_PER_SPLIT.min(remaining);
                    if let Some(live) = self.live_splits.get_mut(&sid) {
                        for (row, start_col, end_col, preview, matched_text) in
                            live.vt.search_visible_screen(query, cap)
                        {
                            hits.push(GlobalSearchHit {
                                window_id: wid.clone(),
                                window_name: window_name.clone(),
                                tab_id: tid.clone(),
                                tab_index: t_idx + 1,
                                tab_title: tab_title.clone(),
                                split_id: sid.clone(),
                                split_index: s_idx + 1,
                                split_count,
                                is_current_window,
                                row,
                                start_col,
                                end_col,
                                preview,
                                matched_text,
                            });
                        }
                    }
                    if hits.len() >= MAX_GLOBAL_HITS {
                        break 'wins;
                    }
                }
            }
        }
        hits
    }

    fn build_tab_summaries(&self, win: &Window) -> Vec<TabSummary> {
        win.tabs
            .iter()
            .filter_map(|tid| self.tabs.get(tid))
            .map(|t| {
                let focused_leaf = t
                    .root
                    .leaf(&t.focused_split)
                    .or_else(|| t.root.leaves().into_iter().next())
                    .expect("tab must have at least 1 leaf");
                TabSummary {
                    id: t.id.clone(),
                    title: compute_tab_title_with_options(
                        t,
                        focused_leaf,
                        self.config.use_pane_title,
                    ),
                    pinned: t.pinned,
                    is_favorite: t.favorite_id.is_some(),
                    split_count: t.root.leaf_count(),
                    is_active: t.id == win.active_tab,
                    preview: Some(preview_from_split_node(&t.root, &t.focused_split)),
                }
            })
            .collect()
    }

    pub fn build_ui_snapshot(&self, window_id: &WindowId, cols: u16, rows: u16) -> UiSnapshot {
        let win = self
            .windows
            .get(window_id)
            .expect("window must exist for snapshot");

        let windows: Vec<WindowSummary> = self
            .window_order
            .iter()
            .filter_map(|wid| self.windows.get(wid))
            .map(|w| WindowSummary {
                id: w.id.clone(),
                name: w.name.clone(),
                tab_count: w.tabs.len(),
                is_current: &w.id == window_id,
                tabs: self.build_tab_summaries(w),
            })
            .collect();

        let tabs = self.build_tab_summaries(win);

        let active_tab_obj = self.tabs.get(&win.active_tab);
        let (splits, borders, focused_split, zoomed, focused_ssh) =
            if let Some(tab) = active_tab_obj {
                let (rects, borders) = self.tab_layout_for_size(tab, cols, rows);
                let mut splits = Vec::with_capacity(rects.len());
                for (sid, rect) in rects {
                    if let Some(leaf) = tab.root.leaf(&sid) {
                        let mouse_mode = self
                            .live_splits
                            .get(&sid)
                            .map(|ls| ls.vt.mouse_mode())
                            .unwrap_or_default();
                        splits.push(SplitLayoutInfo {
                            id: sid.clone(),
                            rect,
                            focused: sid == tab.focused_split,
                            cwd: leaf.cwd.to_string_lossy().into_owned(),
                            process_name: leaf.process_name.clone(),
                            ssh: leaf.ssh.clone(),
                            pending_reconnect_cmd: leaf.pending_reconnect_cmd.clone(),
                            mouse_mode,
                            pane_title: leaf.pane_title.clone(),
                        });
                    }
                }
                let focused_ssh = tab
                    .root
                    .leaf(&tab.focused_split)
                    .and_then(|l| l.ssh.clone());
                (
                    splits,
                    borders,
                    tab.focused_split.clone(),
                    tab.zoomed_split.is_some(),
                    focused_ssh,
                )
            } else {
                (Vec::new(), Vec::new(), SplitId::default(), false, None)
            };

        let mut archived_tabs = Vec::new();
        for tab in self.tabs.values() {
            if !tab.is_archived() {
                continue;
            }
            let Some(wid) = self.tab_window.get(&tab.id) else {
                continue;
            };
            let wname = self
                .windows
                .get(wid)
                .map(|w| w.name.clone())
                .unwrap_or_else(|| "main".to_string());
            let focused_leaf = tab
                .root
                .leaf(&tab.focused_split)
                .or_else(|| tab.root.leaves().into_iter().next());
            let title = focused_leaf
                .map(|l| compute_tab_title(tab, l))
                .unwrap_or_else(|| "tab".to_string());
            let warm = matches!(tab.lifecycle, TabLifecycle::WarmArchived { .. });
            let archived_at = tab.archived_at().unwrap_or(0);

            let ssh_alias = tab
                .root
                .leaves()
                .into_iter()
                .find_map(|l| l.ssh.as_ref().map(|s| s.alias.clone()));

            let status_label = if warm {
                if let Some(ref alias) = ssh_alias {
                    format!("● ⇄ {alias}")
                } else {
                    let proc_name = tab
                        .root
                        .leaves()
                        .into_iter()
                        .find(|l| !l.process_name.is_empty())
                        .map(|l| l.process_name.as_str())
                        .unwrap_or("running");
                    format!("● running: {proc_name}")
                }
            } else {
                "○ cold".to_string()
            };

            archived_tabs.push(ArchivedTabSummary {
                id: tab.id.clone(),
                window_id: wid.clone(),
                window_name: wname,
                title,
                warm,
                archived_at,
                status_label,
                ssh_alias,
                split_count: tab.root.leaf_count(),
                preview: Some(preview_from_split_node(&tab.root, &tab.focused_split)),
            });
        }
        archived_tabs.sort_by_key(|a| std::cmp::Reverse(a.archived_at));

        let favorites: Vec<FavoriteSummary> = self
            .favorite_order
            .iter()
            .filter_map(|fid| self.favorites.get(fid))
            .map(|f| FavoriteSummary {
                id: f.id.clone(),
                name: f.name.clone(),
                split_count: count_blueprint_leaves(&f.layout),
                preview: Some(preview_from_blueprint(&f.layout)),
            })
            .collect();

        let mut recent_tabs: Vec<TabId> = win.tabs.clone();
        recent_tabs.sort_by(|a, b| {
            let a_active = *a == win.active_tab;
            let b_active = *b == win.active_tab;
            b_active.cmp(&a_active).then_with(|| {
                let a_seq = self.tab_focus_seq.get(a).copied().unwrap_or(0);
                let b_seq = self.tab_focus_seq.get(b).copied().unwrap_or(0);
                let a_ts = self.tabs.get(a).map_or(0, |t| t.last_focused_at);
                let b_ts = self.tabs.get(b).map_or(0, |t| t.last_focused_at);
                b_seq.cmp(&a_seq).then_with(|| b_ts.cmp(&a_ts))
            })
        });

        UiSnapshot {
            window_id: win.id.clone(),
            window_name: win.name.clone(),
            windows,
            active_tab: win.active_tab.clone(),
            tabs,
            focused_split,
            zoomed,
            sync_typing: self.sync_typing_tabs.contains(&win.active_tab),
            splits,
            borders,
            focused_ssh,
            archive_count: archived_tabs.len(),
            archived_tabs,
            favorites,
            ssh_hosts: self.ssh_hosts.clone(),
            recent_tabs,
        }
    }

    pub async fn handle_client_msg(&mut self, client_id: u64, msg: termul_proto::ClientMsg) {
        use termul_proto::ClientMsg;
        match msg {
            ClientMsg::Hello {
                protocol_version,
                cols,
                rows,
                window,
                create_if_missing,
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    self.try_send_to_client(
                        client_id,
                        ServerMsg::VersionMismatch {
                            server_version: PROTOCOL_VERSION,
                            client_version: protocol_version,
                        },
                    );
                    return;
                }

                let win_id = if let Some(ref name) = window {
                    if let Some(existing) = self.windows.values().find(|w| w.name == *name) {
                        existing.id.clone()
                    } else if create_if_missing {
                        self.resolve_or_create_window(Some(name))
                    } else {
                        self.try_send_to_client(
                            client_id,
                            ServerMsg::ActionAck {
                                ok: false,
                                error: Some(format!("window '{name}' does not exist")),
                            },
                        );
                        return;
                    }
                } else {
                    self.resolve_or_create_window(None)
                };

                let cols = cols.max(1);
                let rows = rows.max(1);
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.window_id = Some(win_id.clone());
                    client.cols = cols;
                    client.rows = rows;
                    client.interactive = true;
                    client.needs_full_sync = false;
                    client.needs_state_delta = false;
                }
                let area = self.content_area(cols, rows);
                if let Some(active_tab) = self.windows.get(&win_id).map(|w| w.active_tab.clone()) {
                    if !active_tab.as_str().is_empty() {
                        self.ensure_tab_hydrated(&active_tab, area);
                        self.resize_tab_splits(&active_tab, cols, rows);
                    }
                }
                let snap = self.build_ui_snapshot(&win_id, cols, rows);
                self.try_send_to_client(
                    client_id,
                    ServerMsg::Welcome {
                        window_id: win_id.clone(),
                        config: Box::new(self.config.clone()),
                        state: Box::new(snap),
                    },
                );
                self.send_full_active_grid_to_client(client_id).await;
                // Keep other clients attached to the same window synced if dimensions changed.
                self.broadcast_window_state_except(&win_id, Some(client_id))
                    .await;
            }
            ClientMsg::OneShot { action } => {
                // Execute headless CLI action without registering an interactive client
                // or resizing active user PTYs to a bogus 80x24 size.
                let (win_id, cols, rows) = self.preferred_oneshot_target();
                let res = self
                    .handle_action_inner(Some(client_id), win_id, cols, rows, action, true)
                    .await;
                self.try_send_to_client(
                    client_id,
                    ServerMsg::ActionAck {
                        ok: res.is_ok(),
                        error: res.err(),
                    },
                );
            }
            ClientMsg::Resize { cols, rows } => {
                let win_id = match self.clients.get_mut(&client_id) {
                    Some(c) => {
                        c.cols = cols.max(1);
                        c.rows = rows.max(1);
                        match c.window_id.clone() {
                            Some(wid) => wid,
                            None => return,
                        }
                    }
                    None => return,
                };
                if let Some(active_tab) = self.windows.get(&win_id).map(|w| w.active_tab.clone()) {
                    if !active_tab.as_str().is_empty() {
                        self.resize_tab_splits(&active_tab, cols, rows);
                    }
                }
                self.broadcast_window_state(&win_id).await;
            }
            ClientMsg::InputBytes { split_id, bytes } => {
                let (tab_id, targets) = self.input_target_splits(&split_id);
                let mut cleared_reconnect_win = None;
                if !bytes.is_empty() {
                    if let Some(ref tid) = tab_id {
                        if let Some(tab) = self.tabs.get_mut(tid) {
                            tab.last_focused_at = now_unix_secs();
                            for target in &targets {
                                if let Some(leaf) = tab.root.leaf_mut(target) {
                                    if leaf.pending_reconnect_cmd.take().is_some() {
                                        cleared_reconnect_win = self.tab_window.get(tid).cloned();
                                    }
                                }
                            }
                        }
                    }
                    self.last_activity = std::time::Instant::now();
                }
                for target in &targets {
                    if let Some(live) = self.live_splits.get_mut(target) {
                        if !bytes.is_empty() {
                            live.inspect_dirty = true;
                            if live.vt.exit_scrollback_mode() {
                                live.dirty = true;
                                live.force_full = true;
                            }
                        }
                        if let Some(ref pty) = live.pty {
                            let _ = pty.write_user_input(&bytes);
                        }
                    }
                }
                if let Some(wid) = cleared_reconnect_win {
                    self.broadcast_window_state(&wid).await;
                }
            }
            ClientMsg::Paste { split_id, text } => {
                let (tab_id, targets) = self.input_target_splits(&split_id);
                let mut cleared_reconnect_win = None;
                if !text.is_empty() {
                    if let Some(ref tid) = tab_id {
                        if let Some(tab) = self.tabs.get_mut(tid) {
                            tab.last_focused_at = now_unix_secs();
                            for target in &targets {
                                if let Some(leaf) = tab.root.leaf_mut(target) {
                                    if leaf.pending_reconnect_cmd.take().is_some() {
                                        cleared_reconnect_win = self.tab_window.get(tid).cloned();
                                    }
                                }
                            }
                        }
                    }
                    self.last_activity = std::time::Instant::now();
                }
                for target in &targets {
                    if let Some(live) = self.live_splits.get_mut(target) {
                        if !text.is_empty() {
                            live.inspect_dirty = true;
                            if live.vt.exit_scrollback_mode() {
                                live.dirty = true;
                                live.force_full = true;
                            }
                        }
                        let bracketed = live.vt.bracketed_paste_enabled();
                        if let Some(ref pty) = live.pty {
                            if bracketed {
                                let mut payload = Vec::with_capacity(text.len() + 12);
                                payload.extend_from_slice(b"\x1b[200~");
                                payload.extend_from_slice(text.as_bytes());
                                payload.extend_from_slice(b"\x1b[201~");
                                let _ = pty.write_user_input(&payload);
                            } else {
                                let _ = pty.write_user_input(text.as_bytes());
                            }
                        }
                    }
                }
                if let Some(wid) = cleared_reconnect_win {
                    self.broadcast_window_state(&wid).await;
                }
            }
            ClientMsg::Action(action) => {
                self.handle_action(client_id, action).await;
            }
            ClientMsg::SearchScrollback {
                split_id,
                query,
                mode,
            } => {
                let (matches, error) = match self.live_splits.get_mut(&split_id) {
                    Some(ls) => match ls.vt.search_scrollback_with_mode(&query, mode) {
                        Ok(hits) => (hits, None),
                        Err(err) => (Vec::new(), Some(err)),
                    },
                    None => (Vec::new(), None),
                };
                if let Some(first) = matches.last() {
                    if let Some(ls) = self.live_splits.get_mut(&split_id) {
                        if !ls.vt.in_scrollback_mode() {
                            ls.vt.scroll_to_offset(first.line_offset);
                            ls.dirty = true;
                            ls.force_full = true;
                        }
                    }
                }
                self.try_send_to_client(
                    client_id,
                    ServerMsg::SearchResults {
                        split_id,
                        matches,
                        error,
                    },
                );
            }
            ClientMsg::SearchVisibleSplits { query, mode } => {
                let win_id = self
                    .clients
                    .get(&client_id)
                    .and_then(|c| c.window_id.clone())
                    .filter(|wid| self.windows.contains_key(wid))
                    .unwrap_or_else(|| self.preferred_oneshot_target().0);
                let visible_sids: Vec<SplitId> = self
                    .windows
                    .get(&win_id)
                    .and_then(|w| self.tabs.get(&w.active_tab))
                    .map(|tab| {
                        if let Some(ref z) = tab.zoomed_split {
                            vec![z.clone()]
                        } else {
                            tab.root.leaves().into_iter().map(|l| l.id.clone()).collect()
                        }
                    })
                    .unwrap_or_default();
                let mut results = Vec::new();
                let mut error = None;
                for sid in visible_sids {
                    if let Some(ls) = self.live_splits.get_mut(&sid) {
                        match ls.vt.search_visible_screen_with_mode(&query, mode) {
                            Ok(hits) => {
                                if !hits.is_empty() {
                                    results.push((sid, hits));
                                }
                            }
                            Err(err) => {
                                results.clear();
                                error = Some(err);
                                break;
                            }
                        }
                    }
                }
                self.try_send_to_client(
                    client_id,
                    ServerMsg::VisibleSplitsSearchResults {
                        query,
                        mode,
                        results,
                        error,
                    },
                );
            }
            ClientMsg::GlobalSearch { query } => {
                let hits = self.run_global_search(client_id, &query);
                self.try_send_to_client(
                    client_id,
                    ServerMsg::GlobalSearchResults { query, hits },
                );
            }
            ClientMsg::ExtractPaneItems { split_id } => {
                let cwd = self
                    .find_tab_by_split(&split_id)
                    .and_then(|tid| self.tabs.get(&tid))
                    .and_then(|t| t.root.leaf(&split_id))
                    .map(|l| l.cwd.clone())
                    .unwrap_or_else(Self::default_cwd);
                let items = self
                    .live_splits
                    .get_mut(&split_id)
                    .map(|ls| ls.vt.extract_pane_items(&cwd, 500))
                    .unwrap_or_default();
                self.try_send_to_client(
                    client_id,
                    ServerMsg::ExtractedItems { split_id, items },
                );
            }
            ClientMsg::ScrollViewport { split_id, delta } => {
                if let Some(ls) = self.live_splits.get_mut(&split_id) {
                    ls.vt.scroll_display(delta);
                    ls.dirty = true;
                    ls.force_full = true;
                }
            }
            ClientMsg::Scrollback { split_id, action } => {
                let clip = if let Some(ls) = self.live_splits.get_mut(&split_id) {
                    let text = ls.vt.apply_scrollback_action(action);
                    ls.dirty = true;
                    ls.force_full = true;
                    text
                } else {
                    None
                };
                if let Some(text) = clip {
                    self.try_send_to_client(client_id, ServerMsg::ClipboardText { text });
                }
            }
            ClientMsg::CopySelection {
                split_id,
                start_col,
                start_row,
                end_col,
                end_row,
            } => {
                if let Some(ls) = self.live_splits.get_mut(&split_id) {
                    let text = ls.vt.extract_selection(start_col, start_row, end_col, end_row);
                    if !text.is_empty() {
                        self.try_send_to_client(client_id, ServerMsg::ClipboardText { text });
                    }
                }
            }
            ClientMsg::QueryStatus => {
                let win_id = self
                    .clients
                    .get(&client_id)
                    .and_then(|c| c.window_id.clone())
                    .filter(|wid| self.windows.contains_key(wid))
                    .unwrap_or_else(|| self.preferred_oneshot_target().0);
                let snap = self.build_ui_snapshot(&win_id, 80, 24);
                self.try_send_to_client(client_id, ServerMsg::StatusDump(Box::new(snap)));
            }
            ClientMsg::Detach => {
                self.previous_window.remove(&client_id);
                if let Some(client) = self.clients.remove(&client_id) {
                    if client.interactive {
                        if let Some(ref wid) = client.window_id {
                            self.exit_window_scrollback_if_no_clients(wid);
                        }
                        self.checkpoint_all_scrollbacks();
                    }
                    let _ = client.tx.try_send(ServerMsg::Detached);
                }
            }
            ClientMsg::Shutdown => {
                self.shutdown_requested = true;
            }
        }
    }

    fn exit_window_scrollback_if_no_clients(&mut self, win_id: &WindowId) {
        let has_interactive = self
            .clients
            .values()
            .any(|c| c.interactive && c.window_id.as_ref() == Some(win_id));
        if has_interactive {
            return;
        }
        let Some(active_tab) = self.windows.get(win_id).map(|w| w.active_tab.clone()) else {
            return;
        };
        let Some(tab) = self.tabs.get(&active_tab) else {
            return;
        };
        for leaf in tab.root.leaves() {
            if let Some(ls) = self.live_splits.get_mut(&leaf.id) {
                if ls.vt.in_scrollback_mode() {
                    ls.vt.exit_scrollback_mode();
                    ls.dirty = true;
                    ls.force_full = true;
                }
            }
        }
    }

    pub fn handle_client_disconnected(&mut self, client_id: u64) {
        self.previous_window.remove(&client_id);
        if let Some(client) = self.clients.remove(&client_id) {
            if client.interactive {
                if let Some(ref wid) = client.window_id {
                    self.exit_window_scrollback_if_no_clients(wid);
                }
                self.checkpoint_all_scrollbacks();
            }
        }
    }

    fn preferred_oneshot_target(&mut self) -> (WindowId, u16, u16) {
        if let Some((wid, cols, rows)) = self
            .clients
            .values()
            .filter(|c| c.interactive)
            .find_map(|c| {
                c.window_id
                    .as_ref()
                    .filter(|wid| self.windows.contains_key(*wid))
                    .map(|wid| (wid.clone(), c.cols, c.rows))
            })
        {
            return (wid, cols, rows);
        }
        let wid = self.resolve_or_create_window(None);
        (wid, 80, 24)
    }

    fn window_dimensions(&self, win_id: &WindowId) -> (u16, u16) {
        self.clients
            .values()
            .find(|c| c.interactive && c.window_id.as_ref() == Some(win_id))
            .map(|c| (c.cols, c.rows))
            .unwrap_or((80, 24))
    }

    /// Hydrates, resizes, and marks full redraw on `win_id`'s current `active_tab`.
    pub fn activate_and_hydrate_window_tab(&mut self, win_id: &WindowId) {
        let Some(active_tab) = self.windows.get(win_id).map(|w| w.active_tab.clone()) else {
            return;
        };
        if active_tab.as_str().is_empty() {
            return;
        }
        let (cols, rows) = self.window_dimensions(win_id);
        let area = self.content_area(cols, rows);
        self.ensure_tab_hydrated(&active_tab, area);
        self.resize_tab_splits(&active_tab, cols, rows);
        self.mark_tab_full_redraw(&active_tab);
    }

    async fn handle_action(&mut self, client_id: u64, action: CommandAction) {
        let Some((win_id, cols, rows)) = self.clients.get(&client_id).and_then(|c| {
            let wid = c.window_id.clone()?;
            self.windows
                .contains_key(&wid)
                .then_some((wid, c.cols, c.rows))
        }) else {
            return;
        };

        if let Err(err) = self
            .handle_action_inner(Some(client_id), win_id, cols, rows, action, false)
            .await
        {
            self.notify_client(client_id, NoticeLevel::Warning, &err).await;
        }
    }

    async fn handle_action_inner(
        &mut self,
        client_id: Option<u64>,
        win_id: WindowId,
        cols: u16,
        rows: u16,
        action: CommandAction,
        is_oneshot: bool,
    ) -> std::result::Result<(), String> {
        match action {
            CommandAction::NewTab { title, cmd } => {
                let cwd = self.focused_cwd_for_window(&win_id);
                let tab = Self::create_new_tab_model(title, cwd);
                let tab_id = tab.id.clone();
                let split_id = tab.focused_split.clone();

                self.record_active_tab_change(&win_id, &tab_id);
                if let Some(win) = self.windows.get_mut(&win_id) {
                    win.tabs.push(tab_id.clone());
                    win.active_tab = tab_id.clone();
                    let tabs_ref = &self.tabs;
                    win.enforce_pinned_prefix(|tid| tabs_ref.get(tid).is_some_and(|t| t.pinned));
                }
                self.tab_window.insert(tab_id.clone(), win_id.clone());
                self.tabs.insert(tab_id.clone(), tab.clone());

                let area = self.content_area(cols, rows);
                self.ensure_tab_hydrated(&tab_id, area);
                if let Some(parts) = cmd {
                    self.write_command_to_pty(&split_id, &parts);
                }
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
                self.mark_tab_full_redraw(&tab_id);
            }
            CommandAction::CloseSplitOrTab { force } => {
                let Some(active_tab_id) = self.windows.get(&win_id).map(|w| w.active_tab.clone())
                else {
                    return Ok(());
                };
                if active_tab_id.as_str().is_empty() {
                    self.close_empty_window(&win_id).await;
                    return Ok(());
                }
                let Some(mut tab) = self.tabs.get(&active_tab_id).cloned() else {
                    return Ok(());
                };

                if tab.root.leaf_count() > 1 {
                    let target_split = tab.focused_split.clone();
                    match tab.root.remove_leaf(&target_split) {
                        RemoveResult::Removed { next_focus } => {
                            if let Some(ls) = self.live_splits.remove(&target_split) {
                                if let Some(pty) = ls.pty {
                                    pty.send_sighup();
                                }
                            }
                            tab.focused_split = next_focus;
                            if tab.zoomed_split.as_ref() == Some(&target_split) {
                                tab.zoomed_split = None;
                            }
                            self.tab_layout_preset.remove(&active_tab_id);
                            self.tabs.insert(active_tab_id.clone(), tab);
                            self.resize_tab_splits(&active_tab_id, cols, rows);
                            self.persist_window_and_tabs(&win_id);
                            self.broadcast_window_state(&win_id).await;
                            self.mark_tab_full_redraw(&active_tab_id);
                        }
                        RemoveResult::RemovedRoot | RemoveResult::NotFound => {}
                    }
                    return Ok(());
                }

                // Single-split tab: check pin guard!
                if tab.pinned && !force {
                    let msg = "Tab is pinned — unpin or confirm force-close";
                    if let Some(cid) = client_id.filter(|_| !is_oneshot) {
                        self.notify_client(cid, NoticeLevel::Warning, msg).await;
                    }
                    return Err(msg.to_string());
                }

                // Close tab and its PTY
                for leaf in tab.root.leaves() {
                    if let Some(ls) = self.live_splits.remove(&leaf.id) {
                        if let Some(pty) = ls.pty {
                            pty.send_sighup();
                        }
                    }
                }
                self.tabs.remove(&active_tab_id);
                self.tab_window.remove(&active_tab_id);
                self.tab_layout_preset.remove(&active_tab_id);
                self.sync_typing_tabs.remove(&active_tab_id);
                self.previous_split.remove(&active_tab_id);
                self.tab_focus_seq.remove(&active_tab_id);
                let _ = self.store.delete_tab(&active_tab_id);

                let mut old_idx = None;
                let mut became_empty = false;
                if let Some(win) = self.windows.get_mut(&win_id) {
                    old_idx = win.tabs.iter().position(|t| t == &active_tab_id);
                    win.tabs.retain(|t| t != &active_tab_id);
                    if win.tabs.is_empty() {
                        became_empty = true;
                    }
                }
                if became_empty {
                    self.clear_stale_previous_tab(&win_id, &active_tab_id, None);
                    self.close_empty_window(&win_id).await;
                    return Ok(());
                }
                let next_active =
                    self.pick_next_active_tab_after_removal(&win_id, &active_tab_id, old_idx);
                if let Some(tid) = next_active {
                    if let Some(win) = self.windows.get_mut(&win_id) {
                        win.active_tab = tid.clone();
                    }
                    self.clear_stale_previous_tab(&win_id, &active_tab_id, Some(&tid));
                    self.touch_tab_mru(&tid);
                    if let Some(t) = self.tabs.get_mut(&tid) {
                        t.last_focused_at = now_unix_secs();
                    }
                    let area = self.content_area(cols, rows);
                    self.ensure_tab_hydrated(&tid, area);
                    self.resize_tab_splits(&tid, cols, rows);
                    self.mark_tab_full_redraw(&tid);
                } else {
                    self.clear_stale_previous_tab(&win_id, &active_tab_id, None);
                }
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
            }
            CommandAction::FocusTab(tab_id) => {
                let in_current = self
                    .windows
                    .get(&win_id)
                    .is_some_and(|w| w.tabs.contains(&tab_id));
                if in_current {
                    self.record_active_tab_change(&win_id, &tab_id);
                    if let Some(win) = self.windows.get_mut(&win_id) {
                        win.active_tab = tab_id.clone();
                    }
                    if let Some(tab) = self.tabs.get_mut(&tab_id) {
                        tab.last_focused_at = now_unix_secs();
                    }
                    let area = self.content_area(cols, rows);
                    self.ensure_tab_hydrated(&tab_id, area);
                    self.resize_tab_splits(&tab_id, cols, rows);
                    self.mark_tab_full_redraw(&tab_id);
                    self.persist_window_and_tabs(&win_id);
                    self.broadcast_window_state(&win_id).await;
                } else {
                    let target_win_id = self
                        .tab_window
                        .get(&tab_id)
                        .cloned()
                        .filter(|wid| self.windows.get(wid).is_some_and(|w| w.tabs.contains(&tab_id)))
                        .ok_or_else(|| "tab does not belong to any active window".to_string())?;
                    self.record_active_tab_change(&target_win_id, &tab_id);
                    if let Some(win) = self.windows.get_mut(&target_win_id) {
                        win.active_tab = tab_id.clone();
                    }
                    if let Some(tab) = self.tabs.get_mut(&tab_id) {
                        tab.last_focused_at = now_unix_secs();
                    }
                    self.switch_window_and_hydrate(
                        client_id,
                        &win_id,
                        &target_win_id,
                        cols,
                        rows,
                        is_oneshot,
                    );
                    self.persist_window_and_tabs(&target_win_id);
                    self.broadcast_all_windows().await;
                }
            }
            CommandAction::ReorderTab {
                tab_id,
                target_index,
            } => {
                if let Some(win) = self.windows.get_mut(&win_id) {
                    if let Some(pos) = win.tabs.iter().position(|t| t == &tab_id) {
                        let item = win.tabs.remove(pos);
                        let clamped = target_index.min(win.tabs.len());
                        win.tabs.insert(clamped, item);
                        let tabs_ref = &self.tabs;
                        win.enforce_pinned_prefix(|tid| {
                            tabs_ref.get(tid).is_some_and(|t| t.pinned)
                        });
                    }
                }
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
            }
            CommandAction::RenameTab { tab_id, title } => {
                let Some(target_win) = self.tab_window.get(&tab_id).cloned() else {
                    return Err("tab not found".to_string());
                };
                let is_archived = if let Some(tab) = self.tabs.get_mut(&tab_id) {
                    tab.title_override = title.filter(|s| !s.trim().is_empty());
                    tab.is_archived()
                } else {
                    return Err("tab not found".to_string());
                };
                if is_archived {
                    if let Some(tab) = self.tabs.get(&tab_id) {
                        let _ = self.store.upsert_tab_and_splits(&target_win, tab, 0);
                    }
                    self.broadcast_all_windows().await;
                } else {
                    self.persist_window_and_tabs(&target_win);
                    if target_win != win_id {
                        self.broadcast_all_windows().await;
                    } else {
                        self.broadcast_window_state(&target_win).await;
                    }
                }
            }
            CommandAction::Split(axis) => {
                let Some(active_tab_id) = self.windows.get(&win_id).map(|w| w.active_tab.clone())
                else {
                    return Err("window has no active tab".to_string());
                };
                if active_tab_id.as_str().is_empty() {
                    return Err("window has no active tab".to_string());
                }
                let new_split_id = SplitId::new();
                let cwd = self
                    .tabs
                    .get(&active_tab_id)
                    .and_then(|t| t.root.leaf(&t.focused_split))
                    .map(|l| l.cwd.clone())
                    .unwrap_or_else(Self::default_cwd);
                let new_leaf = SplitLeaf::new(new_split_id.clone(), cwd.clone());

                let split_ok = if let Some(tab) = self.tabs.get_mut(&active_tab_id) {
                    let target = tab.focused_split.clone();
                    if tab.root.split_leaf(&target, axis, new_leaf) {
                        tab.focused_split = new_split_id.clone();
                        tab.zoomed_split = None;
                        tab.last_focused_at = now_unix_secs();
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };

                if split_ok {
                    self.tab_layout_preset.remove(&active_tab_id);
                    let area = self.content_area(cols, rows);
                    self.ensure_tab_hydrated(&active_tab_id, area);
                    self.resize_tab_splits(&active_tab_id, cols, rows);
                    self.mark_tab_full_redraw(&active_tab_id);
                    self.persist_window_and_tabs(&win_id);
                    self.broadcast_window_state(&win_id).await;
                }
            }
            CommandAction::FocusSplit(split_id) => {
                let Some(active_tab_id) = self.windows.get(&win_id).map(|w| w.active_tab.clone())
                else {
                    return Ok(());
                };
                let mut unzoomed = false;
                if self
                    .tabs
                    .get(&active_tab_id)
                    .is_some_and(|t| t.root.contains_leaf(&split_id))
                {
                    self.record_split_focus_change(&active_tab_id, &split_id);
                    if let Some(tab) = self.tabs.get_mut(&active_tab_id) {
                        if tab.zoomed_split.as_ref().is_some_and(|z| z != &split_id) {
                            tab.zoomed_split = None;
                            unzoomed = true;
                        }
                        tab.focused_split = split_id;
                        tab.last_focused_at = now_unix_secs();
                    }
                }
                if unzoomed {
                    self.resize_tab_splits(&active_tab_id, cols, rows);
                    self.mark_tab_full_redraw(&active_tab_id);
                }
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
            }
            CommandAction::FocusDirection(dir) => {
                let Some(active_tab_id) = self.windows.get(&win_id).map(|w| w.active_tab.clone())
                else {
                    return Ok(());
                };
                let area = self.content_area(cols, rows);
                let next_split = if let Some(tab) = self.tabs.get(&active_tab_id) {
                    if tab.zoomed_split.is_some() {
                        return Ok(());
                    }
                    tab.root.focus_direction(area, &tab.focused_split, dir)
                } else {
                    None
                };
                if let Some(next_id) = next_split {
                    self.record_split_focus_change(&active_tab_id, &next_id);
                    if let Some(tab) = self.tabs.get_mut(&active_tab_id) {
                        tab.focused_split = next_id;
                        tab.last_focused_at = now_unix_secs();
                    }
                }
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
            }
            CommandAction::FocusLastSplit => {
                let Some(active_tab_id) = self.windows.get(&win_id).map(|w| w.active_tab.clone())
                else {
                    return Ok(());
                };
                let target_split = {
                    let Some(tab) = self.tabs.get(&active_tab_id) else {
                        return Ok(());
                    };
                    let cur = tab.focused_split.clone();
                    self.previous_split
                        .get(&active_tab_id)
                        .filter(|sid| *sid != &cur && tab.root.contains_leaf(sid))
                        .cloned()
                };
                if let Some(next_id) = target_split {
                    self.record_split_focus_change(&active_tab_id, &next_id);
                    if let Some(tab) = self.tabs.get_mut(&active_tab_id) {
                        tab.focused_split = next_id;
                        tab.last_focused_at = now_unix_secs();
                    }
                    self.persist_window_and_tabs(&win_id);
                    self.broadcast_window_state(&win_id).await;
                }
            }
            CommandAction::ResizeSplit { dir, delta } => {
                let Some(active_tab_id) = self.windows.get(&win_id).map(|w| w.active_tab.clone())
                else {
                    return Ok(());
                };
                if let Some(tab) = self.tabs.get_mut(&active_tab_id) {
                    let target = tab.focused_split.clone();
                    if tab.root.resize_leaf(&target, dir, delta) {
                        self.tab_layout_preset.remove(&active_tab_id);
                    }
                }
                self.resize_tab_splits(&active_tab_id, cols, rows);
                self.mark_tab_full_redraw(&active_tab_id);
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
            }
            CommandAction::SetBranchRatio { path, ratio } => {
                let Some(active_tab_id) = self.windows.get(&win_id).map(|w| w.active_tab.clone())
                else {
                    return Ok(());
                };
                if let Some(tab) = self.tabs.get_mut(&active_tab_id) {
                    if tab.root.set_branch_ratio(&path, ratio) {
                        self.tab_layout_preset.remove(&active_tab_id);
                    }
                }
                self.resize_tab_splits(&active_tab_id, cols, rows);
                self.mark_tab_full_redraw(&active_tab_id);
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
            }
            CommandAction::JoinPane {
                source_tab,
                source_split,
                axis,
            } => {
                let Some(active_tab_id) = self.windows.get(&win_id).map(|w| w.active_tab.clone())
                else {
                    return Err("window has no active tab".to_string());
                };
                if active_tab_id.as_str().is_empty() {
                    return Err("window has no active tab".to_string());
                }
                self.move_split_between_tabs(
                    &win_id,
                    source_tab,
                    source_split,
                    active_tab_id,
                    axis,
                    true,
                    cols,
                    rows,
                )
                .await?;
            }
            CommandAction::SendPane { target_tab, axis } => {
                let Some(active_tab_id) = self.windows.get(&win_id).map(|w| w.active_tab.clone())
                else {
                    return Err("window has no active tab".to_string());
                };
                if active_tab_id.as_str().is_empty() {
                    return Err("window has no active tab".to_string());
                }
                self.move_split_between_tabs(
                    &win_id,
                    active_tab_id,
                    None,
                    target_tab,
                    axis,
                    false,
                    cols,
                    rows,
                )
                .await?;
            }
            CommandAction::BreakPane => {
                let Some(active_tab_id) = self.windows.get(&win_id).map(|w| w.active_tab.clone())
                else {
                    return Err("window has no active tab".to_string());
                };
                if active_tab_id.as_str().is_empty() {
                    return Err("window has no active tab".to_string());
                }
                let mut src_tab = self
                    .tabs
                    .get(&active_tab_id)
                    .cloned()
                    .ok_or_else(|| "active tab not found".to_string())?;
                if src_tab.root.leaf_count() <= 1 {
                    return Err("cannot break the only pane in a tab".to_string());
                }
                let target_split = src_tab.focused_split.clone();
                let ExtractResult::Extracted { leaf, next_focus } =
                    src_tab.root.extract_leaf(&target_split)
                else {
                    return Err("focused pane not found in tab".to_string());
                };
                src_tab.focused_split = next_focus;
                if src_tab.zoomed_split.as_ref() == Some(&target_split) {
                    src_tab.zoomed_split = None;
                }
                let now = now_unix_secs();
                let new_split_id = leaf.id.clone();
                let new_tab = Tab {
                    id: TabId::new(),
                    title_override: None,
                    pinned: false,
                    favorite_id: None,
                    lifecycle: TabLifecycle::Active,
                    root: SplitNode::Leaf(leaf),
                    focused_split: new_split_id,
                    zoomed_split: None,
                    last_focused_at: now,
                    last_output_at: now,
                };
                let new_tab_id = new_tab.id.clone();

                self.tab_layout_preset.remove(&active_tab_id);
                self.record_active_tab_change(&win_id, &new_tab_id);
                if let Some(win) = self.windows.get_mut(&win_id) {
                    win.tabs.push(new_tab_id.clone());
                    win.active_tab = new_tab_id.clone();
                    let tabs_ref = &self.tabs;
                    win.enforce_pinned_prefix(|id| tabs_ref.get(id).is_some_and(|t| t.pinned));
                }
                self.tab_window.insert(new_tab_id.clone(), win_id.clone());
                self.tabs.insert(new_tab_id.clone(), new_tab.clone());
                self.tabs.insert(active_tab_id.clone(), src_tab.clone());

                // Persist new tab BEFORE old tab so `splits.tab_id` moves first and old tab's
                // stale-split cleanup never deletes the moved split's scrollback.
                let new_pos = self
                    .windows
                    .get(&win_id)
                    .and_then(|w| w.tabs.iter().position(|id| id == &new_tab_id))
                    .unwrap_or(0);
                let _ = self.store.upsert_tab_and_splits(&win_id, &new_tab, new_pos);
                let old_pos = self
                    .windows
                    .get(&win_id)
                    .and_then(|w| w.tabs.iter().position(|id| id == &active_tab_id))
                    .unwrap_or(0);
                let _ = self.store.upsert_tab_and_splits(&win_id, &src_tab, old_pos);

                let area = self.content_area(cols, rows);
                self.ensure_tab_hydrated(&new_tab_id, area);
                self.resize_tab_splits(&new_tab_id, cols, rows);
                self.resize_tab_splits(&active_tab_id, cols, rows);
                self.mark_tab_full_redraw(&new_tab_id);
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
            }
            CommandAction::NextLayout => {
                let Some(active_tab_id) = self.windows.get(&win_id).map(|w| w.active_tab.clone())
                else {
                    return Ok(());
                };
                let Some(leaf_count) = self.tabs.get(&active_tab_id).map(|t| t.root.leaf_count())
                else {
                    return Ok(());
                };
                if leaf_count <= 1 {
                    if let Some(cid) = client_id.filter(|_| !is_oneshot) {
                        self.notify_client(cid, NoticeLevel::Info, "Only 1 pane in tab")
                            .await;
                    }
                    return Ok(());
                }
                let preset = self
                    .tab_layout_preset
                    .get(&active_tab_id)
                    .copied()
                    .map(LayoutPreset::next)
                    .unwrap_or(LayoutPreset::EvenHorizontal);
                self.apply_tab_layout_preset(&win_id, &active_tab_id, preset, cols, rows, client_id, is_oneshot)
                    .await;
            }
            CommandAction::ApplyLayout(preset) => {
                let Some(active_tab_id) = self.windows.get(&win_id).map(|w| w.active_tab.clone())
                else {
                    return Ok(());
                };
                let Some(leaf_count) = self.tabs.get(&active_tab_id).map(|t| t.root.leaf_count())
                else {
                    return Ok(());
                };
                if leaf_count <= 1 {
                    if let Some(cid) = client_id.filter(|_| !is_oneshot) {
                        self.notify_client(cid, NoticeLevel::Info, "Only 1 pane in tab")
                            .await;
                    }
                    return Ok(());
                }
                self.apply_tab_layout_preset(&win_id, &active_tab_id, preset, cols, rows, client_id, is_oneshot)
                    .await;
            }
            CommandAction::ToggleZoom => {
                let Some(active_tab_id) = self.windows.get(&win_id).map(|w| w.active_tab.clone())
                else {
                    return Ok(());
                };
                if let Some(tab) = self.tabs.get_mut(&active_tab_id) {
                    if tab.zoomed_split.is_some() {
                        tab.zoomed_split = None;
                    } else {
                        tab.zoomed_split = Some(tab.focused_split.clone());
                    }
                }
                self.resize_tab_splits(&active_tab_id, cols, rows);
                self.mark_tab_full_redraw(&active_tab_id);
                self.broadcast_window_state(&win_id).await;
            }
            CommandAction::ToggleSyncTyping => {
                let Some(active_tab_id) = self.windows.get(&win_id).map(|w| w.active_tab.clone())
                else {
                    return Ok(());
                };
                let Some(leaf_count) = self.tabs.get(&active_tab_id).map(|t| t.root.leaf_count())
                else {
                    return Ok(());
                };
                let enabled = if self.sync_typing_tabs.contains(&active_tab_id) {
                    self.sync_typing_tabs.remove(&active_tab_id);
                    false
                } else {
                    self.sync_typing_tabs.insert(active_tab_id);
                    true
                };
                self.broadcast_window_state(&win_id).await;
                if let Some(cid) = client_id.filter(|_| !is_oneshot) {
                    let msg = if enabled {
                        if leaf_count == 1 {
                            "Sync typing ON (1 pane)".to_string()
                        } else {
                            format!("Sync typing ON ({leaf_count} panes)")
                        }
                    } else {
                        "Sync typing OFF".to_string()
                    };
                    self.notify_client(cid, NoticeLevel::Info, &msg).await;
                }
            }
            CommandAction::TogglePin(opt_tid) => {
                let tid = opt_tid
                    .or_else(|| self.windows.get(&win_id).map(|w| w.active_tab.clone()))
                    .unwrap_or_else(|| TabId::from(""));
                if tid.as_str().is_empty() {
                    return Err("no tab to pin".to_string());
                }
                let Some(target_win) = self.tab_window.get(&tid).cloned() else {
                    return Err("tab not found".to_string());
                };
                if self.tabs.get(&tid).is_some_and(|t| t.is_archived()) {
                    let msg = "Archived tabs cannot be pinned; restore first";
                    if let Some(cid) = client_id.filter(|_| !is_oneshot) {
                        self.notify_client(cid, NoticeLevel::Warning, msg).await;
                    }
                    return Err(msg.to_string());
                }
                if let Some(tab) = self.tabs.get_mut(&tid) {
                    tab.pinned = !tab.pinned;
                }
                if let Some(win) = self.windows.get_mut(&target_win) {
                    let tabs_ref = &self.tabs;
                    win.enforce_pinned_prefix(|id| tabs_ref.get(id).is_some_and(|t| t.pinned));
                }
                self.persist_window_and_tabs(&target_win);
                self.broadcast_window_state(&target_win).await;
            }
            CommandAction::PinAllTabs => {
                let tab_ids = self
                    .windows
                    .get(&win_id)
                    .map(|w| w.tabs.clone())
                    .unwrap_or_default();
                for tid in tab_ids {
                    if let Some(tab) = self.tabs.get_mut(&tid) {
                        tab.pinned = true;
                    }
                }
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
                if let Some(cid) = client_id.filter(|_| !is_oneshot) {
                    self.notify_client(cid, NoticeLevel::Info, "Pinned all tabs")
                        .await;
                }
            }
            CommandAction::FocusLastTab => {
                let current_active = self
                    .windows
                    .get(&win_id)
                    .map(|w| w.active_tab.clone())
                    .unwrap_or_else(|| TabId::from(""));
                let prev = self
                    .previous_tab
                    .get(&win_id)
                    .filter(|tid| {
                        *tid != &current_active
                            && self
                                .windows
                                .get(&win_id)
                                .is_some_and(|w| w.tabs.contains(*tid))
                    })
                    .cloned()
                    .or_else(|| {
                        let win = self.windows.get(&win_id)?;
                        win.tabs
                            .iter()
                            .filter(|tid| *tid != &current_active)
                            .max_by_key(|tid| {
                                (
                                    self.tab_focus_seq.get(*tid).copied().unwrap_or(0),
                                    self.tabs.get(*tid).map_or(0, |t| t.last_focused_at),
                                )
                            })
                            .cloned()
                    });
                let Some(target_tid) = prev else {
                    return Ok(());
                };
                self.record_active_tab_change(&win_id, &target_tid);
                if let Some(win) = self.windows.get_mut(&win_id) {
                    win.active_tab = target_tid.clone();
                }
                if let Some(tab) = self.tabs.get_mut(&target_tid) {
                    tab.last_focused_at = now_unix_secs();
                }
                let area = self.content_area(cols, rows);
                self.ensure_tab_hydrated(&target_tid, area);
                self.resize_tab_splits(&target_tid, cols, rows);
                self.mark_tab_full_redraw(&target_tid);
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
            }
            CommandAction::SaveFavorite { tab_id, name } => {
                let tid = tab_id
                    .or_else(|| self.windows.get(&win_id).map(|w| w.active_tab.clone()))
                    .unwrap_or_else(|| TabId::from(""));
                let Some(tab) = self.tabs.get(&tid).cloned() else {
                    return Err("tab not found".to_string());
                };
                let target_win = self
                    .tab_window
                    .get(&tid)
                    .cloned()
                    .unwrap_or_else(|| win_id.clone());
                let fav_name = if name.trim().is_empty() {
                    let focused_leaf = tab
                        .root
                        .leaf(&tab.focused_split)
                        .or_else(|| tab.root.leaves().into_iter().next())
                        .expect("leaf");
                    compute_tab_title(&tab, focused_leaf)
                } else {
                    name.trim().to_string()
                };

                // Reuse existing ID if same favorite name exists, else allocate new.
                let existing_id = self
                    .favorites
                    .values()
                    .find(|f| f.name == fav_name)
                    .map(|f| f.id.clone());
                let fav_id = existing_id.unwrap_or_default();
                let bp = FavoriteBlueprint {
                    id: fav_id.clone(),
                    name: fav_name.clone(),
                    layout: BlueprintNode::from_split_node(&tab.root),
                    created_at: now_unix_secs(),
                };

                if !self.favorite_order.contains(&fav_id) {
                    self.favorite_order.push(fav_id.clone());
                }
                self.favorites.insert(fav_id.clone(), bp.clone());
                if let Some(t) = self.tabs.get_mut(&tid) {
                    t.favorite_id = Some(fav_id);
                }
                let _ = self.store.upsert_favorite(&bp);
                self.persist_window_and_tabs(&target_win);
                self.broadcast_all_windows().await;
                if let Some(cid) = client_id.filter(|_| !is_oneshot) {
                    self.notify_client(
                        cid,
                        NoticeLevel::Info,
                        &format!("Saved favorite '{fav_name}'"),
                    )
                    .await;
                }
            }
            CommandAction::SpawnFavorite(fav_id) => {
                let Some(bp) = self.favorites.get(&fav_id).cloned() else {
                    return Err("favorite not found".to_string());
                };
                let (root, startups) = bp.layout.instantiate();
                let focused_split = root.first_leaf_id();
                let now = now_unix_secs();
                let tab = Tab {
                    id: TabId::new(),
                    title_override: Some(bp.name.clone()),
                    pinned: false,
                    favorite_id: Some(fav_id),
                    lifecycle: TabLifecycle::Active,
                    root,
                    focused_split,
                    zoomed_split: None,
                    last_focused_at: now,
                    last_output_at: now,
                };
                let tab_id = tab.id.clone();

                self.record_active_tab_change(&win_id, &tab_id);
                if let Some(win) = self.windows.get_mut(&win_id) {
                    win.tabs.push(tab_id.clone());
                    win.active_tab = tab_id.clone();
                    let tabs_ref = &self.tabs;
                    win.enforce_pinned_prefix(|id| tabs_ref.get(id).is_some_and(|t| t.pinned));
                }
                self.tab_window.insert(tab_id.clone(), win_id.clone());
                self.tabs.insert(tab_id.clone(), tab);

                let area = self.content_area(cols, rows);
                self.ensure_tab_hydrated(&tab_id, area);
                for (sid, cmd_opt) in startups {
                    if let Some(cmd) = cmd_opt {
                        self.write_command_to_pty(&sid, &cmd);
                    }
                }
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
                self.mark_tab_full_redraw(&tab_id);
            }
            CommandAction::RenameFavorite {
                favorite_id,
                new_name,
            } => {
                let trimmed = new_name.trim();
                if trimmed.is_empty() {
                    return Err("favorite name cannot be empty".to_string());
                }
                if !self.favorites.contains_key(&favorite_id) {
                    return Err("favorite not found".to_string());
                }
                if self
                    .favorites
                    .values()
                    .any(|f| f.id != favorite_id && f.name == trimmed)
                {
                    return Err(format!("favorite '{trimmed}' already exists"));
                }
                if let Some(bp) = self.favorites.get_mut(&favorite_id) {
                    bp.name = trimmed.to_string();
                    let _ = self.store.upsert_favorite(bp);
                }
                self.broadcast_all_windows().await;
            }
            CommandAction::DeleteFavorite(fav_id) => {
                if !self.favorites.contains_key(&fav_id) {
                    return Err("favorite not found".to_string());
                }
                self.favorites.remove(&fav_id);
                self.favorite_order.retain(|f| f != &fav_id);
                for tab in self.tabs.values_mut() {
                    if tab.favorite_id.as_ref() == Some(&fav_id) {
                        tab.favorite_id = None;
                    }
                }
                let _ = self.store.delete_favorite(&fav_id);
                self.broadcast_all_windows().await;
            }
            CommandAction::ArchiveTab(opt_tid) => {
                let tid = opt_tid
                    .or_else(|| self.windows.get(&win_id).map(|w| w.active_tab.clone()))
                    .unwrap_or_else(|| TabId::from(""));
                if tid.as_str().is_empty() {
                    return Err("no active tab to archive".to_string());
                }
                if !self.tabs.contains_key(&tid) {
                    return Err("tab not found".to_string());
                }
                if self.tabs.get(&tid).is_some_and(|t| t.pinned) {
                    let msg = "Pinned tabs cannot be archived; unpin first";
                    if let Some(cid) = client_id.filter(|_| !is_oneshot) {
                        self.notify_client(cid, NoticeLevel::Warning, msg).await;
                    }
                    return Err(msg.to_string());
                }
                if let Some(actual_win) = self.archive_tab_internal(&tid, now_unix_secs()) {
                    // Hydrate and resize newly exposed active tab BEFORE broadcasting state.
                    self.activate_and_hydrate_window_tab(&actual_win);
                    self.broadcast_all_windows().await;
                }
            }
            CommandAction::RestoreTab(tid) => {
                let Some(tab) = self.tabs.get_mut(&tid) else {
                    return Err("archived tab not found".to_string());
                };
                if !tab.is_archived() {
                    return Ok(());
                }
                tab.lifecycle = TabLifecycle::Active;
                tab.last_focused_at = now_unix_secs();

                // Attach back to its originating window or current client's window.
                let target_win = self
                    .tab_window
                    .get(&tid)
                    .filter(|wid| self.windows.contains_key(*wid))
                    .cloned()
                    .unwrap_or_else(|| win_id.clone());
                self.tab_window.insert(tid.clone(), target_win.clone());

                self.record_active_tab_change(&target_win, &tid);
                if let Some(win) = self.windows.get_mut(&target_win) {
                    if !win.tabs.contains(&tid) {
                        win.tabs.push(tid.clone());
                    }
                    win.active_tab = tid.clone();
                    let tabs_ref = &self.tabs;
                    win.enforce_pinned_prefix(|id| tabs_ref.get(id).is_some_and(|t| t.pinned));
                }
                if let Some(cid) = client_id.filter(|_| !is_oneshot) {
                    if let Some(client) = self.clients.get_mut(&cid) {
                        client.window_id = Some(target_win.clone());
                    }
                }

                // Always ensure every split has a live PTY (safe no-op for already-live warm splits).
                let area = self.content_area(cols, rows);
                self.ensure_tab_hydrated(&tid, area);
                self.resize_tab_splits(&tid, cols, rows);
                self.mark_tab_full_redraw(&tid);
                self.persist_window_and_tabs(&target_win);
                self.broadcast_all_windows().await;
            }
            CommandAction::DeleteArchivedTab(tid) => {
                let is_archived = self.tabs.get(&tid).is_some_and(|t| t.is_archived());
                if !is_archived {
                    return Err("tab is not archived".to_string());
                }
                if let Some(tab) = self.tabs.remove(&tid) {
                    for leaf in tab.root.leaves() {
                        if let Some(ls) = self.live_splits.remove(&leaf.id) {
                            if let Some(pty) = ls.pty {
                                pty.send_sighup();
                            }
                        }
                    }
                }
                self.tab_window.remove(&tid);
                self.sync_typing_tabs.remove(&tid);
                let _ = self.store.delete_tab(&tid);
                self.broadcast_all_windows().await;
            }
            CommandAction::SwitchOrCreateWindow(name) => {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    return Err("window name cannot be empty".to_string());
                }
                let new_win_id = self.resolve_or_create_window(Some(trimmed));
                self.switch_window_and_hydrate(
                    client_id,
                    &win_id,
                    &new_win_id,
                    cols,
                    rows,
                    is_oneshot,
                );
                self.broadcast_all_windows().await;
            }
            CommandAction::CreateWindow { name } => {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    return Err("window name cannot be empty".to_string());
                }
                if self.windows.values().any(|w| w.name == trimmed) {
                    return Err(format!("window '{trimmed}' already exists"));
                }
                let new_win_id = self.resolve_or_create_window(Some(trimmed));
                self.switch_window_and_hydrate(
                    client_id,
                    &win_id,
                    &new_win_id,
                    cols,
                    rows,
                    is_oneshot,
                );
                self.broadcast_all_windows().await;
            }
            CommandAction::SwitchWindow(name) => {
                let target_win_id = self.resolve_window_id(Some(&name), &win_id)?;
                self.switch_window_and_hydrate(
                    client_id,
                    &win_id,
                    &target_win_id,
                    cols,
                    rows,
                    is_oneshot,
                );
                self.broadcast_all_windows().await;
            }
            CommandAction::SwitchLastWindow => {
                let candidate = client_id
                    .filter(|_| !is_oneshot)
                    .and_then(|cid| self.previous_window.get(&cid).cloned())
                    .or_else(|| self.last_window.clone())
                    .filter(|wid| wid != &win_id && self.windows.contains_key(wid))
                    .or_else(|| {
                        self.window_order
                            .iter()
                            .find(|wid| *wid != &win_id && self.windows.contains_key(*wid))
                            .cloned()
                    });
                let Some(target_win_id) = candidate else {
                    return Ok(());
                };
                self.switch_window_and_hydrate(
                    client_id,
                    &win_id,
                    &target_win_id,
                    cols,
                    rows,
                    is_oneshot,
                );
                self.broadcast_all_windows().await;
            }
            CommandAction::MoveTabToWindow {
                tab_id,
                target_window,
                follow,
            } => {
                let tid = tab_id
                    .or_else(|| self.windows.get(&win_id).map(|w| w.active_tab.clone()))
                    .unwrap_or_else(|| TabId::from(""));
                if tid.as_str().is_empty() || !self.tabs.contains_key(&tid) {
                    return Err("no active tab to move".to_string());
                }
                if self.tabs.get(&tid).is_some_and(|t| t.is_archived()) {
                    return Err("archived tabs cannot be moved; restore first".to_string());
                }
                let Some(source_win_id) = self.tab_window.get(&tid).cloned() else {
                    return Err("tab window not found".to_string());
                };
                let target_name = target_window.trim();
                if target_name.is_empty() {
                    return Err("target window name cannot be empty".to_string());
                }

                let target_win_id = if let Some(existing_id) = self
                    .windows
                    .values()
                    .find(|w| w.name == target_name || w.id.as_str() == target_name)
                    .map(|w| w.id.clone())
                {
                    if existing_id == source_win_id {
                        return Err(format!("tab is already in window '{target_name}'"));
                    }
                    existing_id
                } else {
                    let new_id = WindowId::new();
                    let new_win = Window {
                        id: new_id.clone(),
                        name: target_name.to_string(),
                        active_tab: tid.clone(),
                        tabs: Vec::new(),
                    };
                    self.window_order.push(new_id.clone());
                    self.windows.insert(new_id.clone(), new_win);
                    new_id
                };

                let mut old_idx = None;
                let mut was_src_active = false;
                let mut source_empty = false;
                if let Some(src_win) = self.windows.get_mut(&source_win_id) {
                    old_idx = src_win.tabs.iter().position(|t| t == &tid);
                    was_src_active = src_win.active_tab == tid;
                    src_win.tabs.retain(|t| t != &tid);
                    if src_win.tabs.is_empty() {
                        source_empty = true;
                        if was_src_active {
                            src_win.active_tab = TabId::from("");
                        }
                    }
                }
                if was_src_active && !source_empty {
                    let next_src =
                        self.pick_next_active_tab_after_removal(&source_win_id, &tid, old_idx);
                    if let Some(next_tid) = next_src {
                        if let Some(src_win) = self.windows.get_mut(&source_win_id) {
                            src_win.active_tab = next_tid.clone();
                        }
                        self.clear_stale_previous_tab(&source_win_id, &tid, Some(&next_tid));
                        self.touch_tab_mru(&next_tid);
                        if let Some(t) = self.tabs.get_mut(&next_tid) {
                            t.last_focused_at = now_unix_secs();
                        }
                    } else {
                        self.clear_stale_previous_tab(&source_win_id, &tid, None);
                    }
                } else {
                    self.clear_stale_previous_tab(&source_win_id, &tid, None);
                }

                self.tab_window.insert(tid.clone(), target_win_id.clone());
                self.record_active_tab_change(&target_win_id, &tid);
                {
                    let tabs_ref = &self.tabs;
                    if let Some(dst_win) = self.windows.get_mut(&target_win_id) {
                        dst_win.tabs.push(tid.clone());
                        dst_win.active_tab = tid.clone();
                        dst_win
                            .enforce_pinned_prefix(|id| tabs_ref.get(id).is_some_and(|t| t.pinned));
                    }
                }

                self.persist_window_and_tabs(&source_win_id);
                self.persist_window_and_tabs(&target_win_id);

                if !source_empty {
                    self.activate_and_hydrate_window_tab(&source_win_id);
                }
                if follow || source_empty {
                    self.switch_window_and_hydrate(
                        client_id,
                        &source_win_id,
                        &target_win_id,
                        cols,
                        rows,
                        is_oneshot,
                    );
                } else {
                    self.activate_and_hydrate_window_tab(&target_win_id);
                }

                if let Some(cid) = client_id.filter(|_| !is_oneshot) {
                    let tab_title = self
                        .tabs
                        .get(&tid)
                        .and_then(|t| {
                            let leaf = t
                                .root
                                .leaf(&t.focused_split)
                                .or_else(|| t.root.leaves().into_iter().next())?;
                            Some(compute_tab_title_with_options(
                                t,
                                leaf,
                                self.config.use_pane_title,
                            ))
                        })
                        .unwrap_or_else(|| "tab".to_string());
                    let target_win_name = self
                        .windows
                        .get(&target_win_id)
                        .map(|w| w.name.clone())
                        .unwrap_or_else(|| target_name.to_string());
                    let msg = format!("Moved '{tab_title}' to '{target_win_name}'");
                    self.notify_client(cid, NoticeLevel::Info, &msg).await;
                }

                self.broadcast_all_windows().await;
            }
            CommandAction::RenameWindow { window, new_name } => {
                let trimmed = new_name.trim();
                if trimmed.is_empty() {
                    return Err("window name cannot be empty".to_string());
                }
                let target_id = self.resolve_window_id(window.as_deref(), &win_id)?;
                if self
                    .windows
                    .values()
                    .any(|w| w.id != target_id && w.name == trimmed)
                {
                    return Err(format!("window '{trimmed}' already exists"));
                }
                let pos = self
                    .window_order
                    .iter()
                    .position(|id| id == &target_id)
                    .unwrap_or(0);
                if let Some(win) = self.windows.get_mut(&target_id) {
                    win.name = trimmed.to_string();
                    let _ = self.store.upsert_window(win, pos);
                }
                self.broadcast_all_windows().await;
            }
            CommandAction::DeleteWindow { window, force } => {
                let target_id = self.resolve_window_id(window.as_deref(), &win_id)?;
                if self.window_order.len() <= 1 {
                    return Err("cannot delete the last remaining window".to_string());
                }
                if !force {
                    let has_pinned = self
                        .windows
                        .get(&target_id)
                        .is_some_and(|w| {
                            w.tabs
                                .iter()
                                .any(|tid| self.tabs.get(tid).is_some_and(|t| t.pinned))
                        });
                    if has_pinned {
                        return Err(
                            "window has pinned tabs — unpin them or use --force to delete"
                                .to_string(),
                        );
                    }
                }
                let _ = self.remove_window_and_cleanup(&target_id);
                self.broadcast_all_windows().await;
            }
            CommandAction::LaunchSsh { alias } => {
                let trimmed = alias.trim().to_string();
                if trimmed.is_empty() {
                    return Err("SSH host alias cannot be empty".to_string());
                }
                let cwd = self.focused_cwd_for_window(&win_id);
                let tab = Self::create_new_tab_model(None, cwd);
                let tab_id = tab.id.clone();
                let split_id = tab.focused_split.clone();

                self.record_active_tab_change(&win_id, &tab_id);
                if let Some(win) = self.windows.get_mut(&win_id) {
                    win.tabs.push(tab_id.clone());
                    win.active_tab = tab_id.clone();
                    let tabs_ref = &self.tabs;
                    win.enforce_pinned_prefix(|id| tabs_ref.get(id).is_some_and(|t| t.pinned));
                }
                self.tab_window.insert(tab_id.clone(), win_id.clone());
                self.tabs.insert(tab_id.clone(), tab);

                let area = self.content_area(cols, rows);
                self.ensure_tab_hydrated(&tab_id, area);
                // Pass `--` before the host alias to prevent option injection (e.g. `-oProxyCommand=...`).
                self.write_command_to_pty(&split_id, &["ssh".to_string(), "--".to_string(), trimmed]);
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
                self.mark_tab_full_redraw(&tab_id);
            }
            CommandAction::TriggerReconnect(split_id) => {
                let found = self.find_tab_by_split(&split_id).and_then(|tid| {
                    let target_win = self.tab_window.get(&tid).cloned()?;
                    let cmd = self.tabs.get_mut(&tid).and_then(|t| {
                        t.root
                            .leaf_mut(&split_id)
                            .and_then(|l| l.pending_reconnect_cmd.take())
                    })?;
                    Some((target_win, cmd))
                });
                if let Some((target_win, cmd)) = found {
                    self.write_command_to_pty(&split_id, &cmd);
                    self.persist_window_and_tabs(&target_win);
                    self.broadcast_window_state(&target_win).await;
                }
            }
            CommandAction::ScrollToLine {
                split_id,
                line_offset,
            } => {
                if let Some(ls) = self.live_splits.get_mut(&split_id) {
                    ls.vt.scroll_to_offset(line_offset);
                    ls.dirty = true;
                    ls.force_full = true;
                }
            }
            CommandAction::SetTabBarPosition(pos) => {
                if self.config.tab_bar_position != pos {
                    self.config.tab_bar_position = pos;
                    self.apply_tab_bar_layout_change().await;
                }
                self.broadcast_config_updated();
                self.broadcast_all_windows().await;
            }
            CommandAction::UpdateConfig(boxed_cfg) => {
                let new_config = *boxed_cfg;
                let layout_changed = self.config.tab_bar_position != new_config.tab_bar_position
                    || self.config.tab_bar_width != new_config.tab_bar_width
                    || self.config.padding != new_config.padding;
                let ssh_cfg_changed = self.config.ssh.index_ssh_config_in_switcher
                    != new_config.ssh.index_ssh_config_in_switcher;
                self.config = new_config;
                self.pending_archive_secs =
                    Some(self.config.archive.idle_timeout_secs().clamp(1, 60));
                if ssh_cfg_changed {
                    self.ssh_hosts = if self.config.ssh.index_ssh_config_in_switcher {
                        ccore::ssh_config::list_ssh_host_aliases()
                    } else {
                        Vec::new()
                    };
                }
                let path = ccore::paths::config_path();
                if let Ok(body) = self.config.to_toml_string() {
                    if let Err(err) = ccore::config_store::write_config(&body) {
                        let msg =
                            format!("Saved in memory; failed writing {}: {err}", path.display());
                        if let Some(cid) = client_id.filter(|_| !is_oneshot) {
                            self.notify_client(cid, NoticeLevel::Warning, &msg).await;
                        }
                    }
                }
                if layout_changed {
                    self.apply_tab_bar_layout_change().await;
                }
                self.broadcast_config_updated();
                self.broadcast_all_windows().await;
            }
            CommandAction::OpenConfigFile => {
                let path = ccore::paths::config_path();
                if !ccore::config_store::config_exists() {
                    let body = self
                        .config
                        .to_toml_string()
                        .map_err(|err| format!("failed to serialize config: {err}"))?;
                    if let Err(err) = ccore::config_store::write_config(&body) {
                        return Err(format!("failed to create {}: {err}", path.display()));
                    }
                }
                let editor = ccore::host_info::preferred_editor();
                let cwd = self.focused_cwd_for_window(&win_id);
                let tab = Self::create_new_tab_model(Some("config.toml".to_string()), cwd);
                let tab_id = tab.id.clone();
                let split_id = tab.focused_split.clone();

                self.record_active_tab_change(&win_id, &tab_id);
                if let Some(win) = self.windows.get_mut(&win_id) {
                    win.tabs.push(tab_id.clone());
                    win.active_tab = tab_id.clone();
                    let tabs_ref = &self.tabs;
                    win.enforce_pinned_prefix(|id| tabs_ref.get(id).is_some_and(|t| t.pinned));
                }
                self.tab_window.insert(tab_id.clone(), win_id.clone());
                self.tabs.insert(tab_id.clone(), tab);

                let area = self.content_area(cols, rows);
                self.ensure_tab_hydrated(&tab_id, area);
                self.write_command_to_pty(
                    &split_id,
                    &[editor, path.to_string_lossy().into_owned()],
                );
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
                self.mark_tab_full_redraw(&tab_id);
            }
            CommandAction::OpenPathInEditor { path, line } => {
                let clean_path = path.replace('\0', "");
                let trimmed = clean_path.trim();
                if trimmed.is_empty() {
                    return Err("path cannot be empty".to_string());
                }
                let safe_path = if !trimmed.starts_with('/') && trimmed.starts_with('-') {
                    format!("./{trimmed}")
                } else {
                    trimmed.to_string()
                };
                let editor_raw = ccore::host_info::preferred_editor();
                let mut cmd_parts: Vec<String> = editor_raw
                    .split_whitespace()
                    .map(str::to_string)
                    .collect();
                if cmd_parts.is_empty() {
                    cmd_parts.push("vi".to_string());
                }
                let editor_bin = Path::new(&cmd_parts[0])
                    .file_name()
                    .map(|s| s.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default();
                if let Some(ln) = line.filter(|&n| n > 0) {
                    match editor_bin.as_str() {
                        "vi" | "vim" | "nvim" | "view" | "nano" | "emacs" | "less" => {
                            cmd_parts.push(format!("+{ln}"));
                            cmd_parts.push(safe_path.clone());
                        }
                        "hx" | "helix" | "micro" => {
                            cmd_parts.push(format!("{safe_path}:{ln}"));
                        }
                        _ => {
                            cmd_parts.push(safe_path.clone());
                        }
                    }
                } else {
                    cmd_parts.push(safe_path.clone());
                }

                let title = Path::new(&safe_path)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "editor".to_string());
                let cwd = self.focused_cwd_for_window(&win_id);
                let tab = Self::create_new_tab_model(Some(title), cwd);
                let tab_id = tab.id.clone();
                let split_id = tab.focused_split.clone();

                self.record_active_tab_change(&win_id, &tab_id);
                if let Some(win) = self.windows.get_mut(&win_id) {
                    win.tabs.push(tab_id.clone());
                    win.active_tab = tab_id.clone();
                    let tabs_ref = &self.tabs;
                    win.enforce_pinned_prefix(|id| tabs_ref.get(id).is_some_and(|t| t.pinned));
                }
                self.tab_window.insert(tab_id.clone(), win_id.clone());
                self.tabs.insert(tab_id.clone(), tab);

                let area = self.content_area(cols, rows);
                self.ensure_tab_hydrated(&tab_id, area);
                self.write_command_to_pty(&split_id, &cmd_parts);
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
                self.mark_tab_full_redraw(&tab_id);
            }
            CommandAction::ReloadConfig => {
                self.reload_config().await?;
            }
        }
        Ok(())
    }

    fn focused_cwd_for_window(&self, win_id: &WindowId) -> PathBuf {
        self.windows
            .get(win_id)
            .and_then(|w| self.tabs.get(&w.active_tab))
            .and_then(|t| t.root.leaf(&t.focused_split))
            .map(|l| l.cwd.clone())
            .unwrap_or_else(Self::default_cwd)
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_tab_layout_preset(
        &mut self,
        win_id: &WindowId,
        tab_id: &TabId,
        preset: LayoutPreset,
        cols: u16,
        rows: u16,
        client_id: Option<u64>,
        is_oneshot: bool,
    ) {
        if let Some(tab) = self.tabs.get_mut(tab_id) {
            tab.root.apply_layout(preset);
            tab.zoomed_split = None;
            tab.last_focused_at = now_unix_secs();
        }
        self.tab_layout_preset.insert(tab_id.clone(), preset);
        self.resize_tab_splits(tab_id, cols, rows);
        self.mark_tab_full_redraw(tab_id);
        self.persist_window_and_tabs(win_id);
        self.broadcast_window_state(win_id).await;
        if let Some(cid) = client_id.filter(|_| !is_oneshot) {
            self.notify_client(
                cid,
                NoticeLevel::Info,
                &format!("Layout: {}", preset.label()),
            )
            .await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn move_split_between_tabs(
        &mut self,
        win_id: &WindowId,
        src_tab_id: TabId,
        src_split_opt: Option<SplitId>,
        dst_tab_id: TabId,
        axis: Axis,
        focus_dest: bool,
        cols: u16,
        rows: u16,
    ) -> std::result::Result<(), String> {
        if src_tab_id == dst_tab_id {
            return Err("source and destination tabs must be different".to_string());
        }
        let mut src_tab = self
            .tabs
            .get(&src_tab_id)
            .filter(|t| !t.is_archived())
            .cloned()
            .ok_or_else(|| "source tab not found or archived".to_string())?;
        let mut dst_tab = self
            .tabs
            .get(&dst_tab_id)
            .filter(|t| !t.is_archived())
            .cloned()
            .ok_or_else(|| "destination tab not found or archived".to_string())?;

        let src_win = self
            .tab_window
            .get(&src_tab_id)
            .cloned()
            .unwrap_or_else(|| win_id.clone());
        let dst_win = self
            .tab_window
            .get(&dst_tab_id)
            .cloned()
            .unwrap_or_else(|| win_id.clone());

        let target_split = src_split_opt.unwrap_or_else(|| src_tab.focused_split.clone());
        if src_tab.pinned && src_tab.root.leaf_count() <= 1 {
            return Err("cannot move the only pane out of a pinned tab".to_string());
        }

        let (moved_leaf, src_emptied) = match src_tab.root.extract_leaf(&target_split) {
            ExtractResult::Extracted { leaf, next_focus } => {
                src_tab.focused_split = next_focus;
                if src_tab.zoomed_split.as_ref() == Some(&target_split) {
                    src_tab.zoomed_split = None;
                }
                (leaf, false)
            }
            ExtractResult::ExtractedRoot(leaf) => (leaf, true),
            ExtractResult::NotFound => return Err("source pane not found".to_string()),
        };

        let moved_id = moved_leaf.id.clone();
        let dst_target = dst_tab.focused_split.clone();
        if !dst_tab.root.split_leaf(&dst_target, axis, moved_leaf) {
            return Err("destination pane not found".to_string());
        }
        dst_tab.focused_split = moved_id.clone();
        dst_tab.zoomed_split = None;
        dst_tab.last_focused_at = now_unix_secs();

        self.tab_layout_preset.remove(&dst_tab_id);
        self.tab_layout_preset.remove(&src_tab_id);

        // Insert updated destination tab and persist BEFORE touching/deleting source tab so
        // `splits.tab_id` updates to `dst_tab_id` first and scrollback is never cascade-deleted.
        self.tabs.insert(dst_tab_id.clone(), dst_tab.clone());
        let dst_pos = self
            .windows
            .get(&dst_win)
            .and_then(|w| w.tabs.iter().position(|id| id == &dst_tab_id))
            .unwrap_or(0);
        if let Err(err) = self.store.upsert_tab_and_splits(&dst_win, &dst_tab, dst_pos) {
            warn!("failed to persist destination tab {dst_tab_id}: {err}");
        }

        if src_emptied {
            self.tabs.remove(&src_tab_id);
            self.tab_window.remove(&src_tab_id);
            self.sync_typing_tabs.remove(&src_tab_id);
            self.previous_split.remove(&src_tab_id);
            self.tab_focus_seq.remove(&src_tab_id);
            let mut old_idx = None;
            let mut was_src_active = false;
            let mut src_win_empty = false;
            if let Some(w) = self.windows.get_mut(&src_win) {
                old_idx = w.tabs.iter().position(|id| id == &src_tab_id);
                was_src_active = w.active_tab == src_tab_id;
                w.tabs.retain(|id| id != &src_tab_id);
                if w.tabs.is_empty() {
                    src_win_empty = true;
                    if was_src_active {
                        w.active_tab = TabId::from("");
                    }
                }
            }
            if was_src_active && !src_win_empty {
                let next_src =
                    self.pick_next_active_tab_after_removal(&src_win, &src_tab_id, old_idx);
                if let Some(next_tid) = next_src {
                    if let Some(w) = self.windows.get_mut(&src_win) {
                        w.active_tab = next_tid.clone();
                    }
                    self.clear_stale_previous_tab(&src_win, &src_tab_id, Some(&next_tid));
                } else {
                    self.clear_stale_previous_tab(&src_win, &src_tab_id, None);
                }
            } else {
                self.clear_stale_previous_tab(&src_win, &src_tab_id, None);
            }
            let _ = self.store.delete_tab(&src_tab_id);
        } else {
            self.tabs.insert(src_tab_id.clone(), src_tab.clone());
            let src_pos = self
                .windows
                .get(&src_win)
                .and_then(|w| w.tabs.iter().position(|id| id == &src_tab_id))
                .unwrap_or(0);
            if let Err(err) = self.store.upsert_tab_and_splits(&src_win, &src_tab, src_pos) {
                warn!("failed to persist source tab {src_tab_id}: {err}");
            }
        }

        let target_focus_tab = if focus_dest {
            dst_tab_id.clone()
        } else if !src_emptied {
            src_tab_id.clone()
        } else {
            dst_tab_id.clone()
        };

        if dst_win == src_win {
            if self
                .windows
                .get(&dst_win)
                .is_some_and(|w| w.tabs.contains(&target_focus_tab))
            {
                self.record_active_tab_change(&dst_win, &target_focus_tab);
                if let Some(w) = self.windows.get_mut(&dst_win) {
                    w.active_tab = target_focus_tab.clone();
                }
            }
        } else if focus_dest {
            self.record_active_tab_change(&dst_win, &dst_tab_id);
            if let Some(w) = self.windows.get_mut(&dst_win) {
                w.active_tab = dst_tab_id.clone();
            }
        }

        let area = self.content_area(cols, rows);
        self.ensure_tab_hydrated(&dst_tab_id, area);
        self.resize_tab_splits(&dst_tab_id, cols, rows);
        self.mark_tab_full_redraw(&dst_tab_id);

        if !src_emptied {
            self.ensure_tab_hydrated(&src_tab_id, area);
            self.resize_tab_splits(&src_tab_id, cols, rows);
            self.mark_tab_full_redraw(&src_tab_id);
        } else if src_win != dst_win {
            let next_src = self
                .windows
                .get(&src_win)
                .map(|w| w.active_tab.clone())
                .filter(|id| !id.as_str().is_empty());
            if let Some(tid) = next_src {
                self.ensure_tab_hydrated(&tid, area);
                self.resize_tab_splits(&tid, cols, rows);
                self.mark_tab_full_redraw(&tid);
            }
        }

        self.persist_window_and_tabs(&dst_win);
        if src_win != dst_win {
            self.persist_window_and_tabs(&src_win);
            self.broadcast_all_windows().await;
        } else {
            self.broadcast_window_state(&dst_win).await;
        }
        Ok(())
    }

    fn resize_tab_splits(&mut self, tab_id: &TabId, cols: u16, rows: u16) {
        let Some(tab) = self.tabs.get(tab_id).cloned() else {
            return;
        };
        let (rects, _) = self.tab_layout_for_size(&tab, cols, rows);
        for (sid, rect) in rects {
            if let Some(ls) = self.live_splits.get_mut(&sid) {
                ls.vt.resize(rect.width, rect.height);
                if let Some(ref pty) = ls.pty {
                    let _ = pty.resize(rect.width, rect.height);
                }
                ls.dirty = true;
                ls.force_full = true;
            }
        }
    }

    fn mark_tab_full_redraw(&mut self, tab_id: &TabId) {
        let Some(tab) = self.tabs.get(tab_id) else {
            return;
        };
        for leaf in tab.root.leaves() {
            if let Some(ls) = self.live_splits.get_mut(&leaf.id) {
                ls.dirty = true;
                ls.force_full = true;
            }
        }
    }

    fn persist_window_and_tabs(&mut self, win_id: &WindowId) {
        let Some(win) = self.windows.get(win_id).cloned() else {
            return;
        };
        let win_pos = self
            .window_order
            .iter()
            .position(|id| id == win_id)
            .unwrap_or(0);
        if let Err(err) = self.store.upsert_window(&win, win_pos) {
            warn!("failed to upsert window: {err}");
        }
        for (pos, tid) in win.tabs.iter().enumerate() {
            if let Some(tab) = self.tabs.get(tid) {
                if let Err(err) = self.store.upsert_tab_and_splits(win_id, tab, pos) {
                    warn!("failed to upsert tab {}: {err}", tid);
                }
            }
        }
    }

    fn persist_single_tab(&mut self, win_id: &WindowId, tab_id: &TabId) {
        let Some(tab) = self.tabs.get(tab_id) else {
            return;
        };
        let pos = self
            .windows
            .get(win_id)
            .and_then(|w| w.tabs.iter().position(|t| t == tab_id))
            .unwrap_or(0);
        if let Err(err) = self.store.upsert_tab_and_splits(win_id, tab, pos) {
            warn!("failed to upsert tab {}: {err}", tab_id);
        }
    }

    pub fn handle_pty_output(&mut self, split_id: &SplitId, pty_id: PtyId, bytes: &[u8]) {
        let now_inst = std::time::Instant::now();
        let Some(ls) = self.live_splits.get_mut(split_id) else {
            return;
        };
        if ls.pty_id != pty_id {
            return;
        }
        let events = ls.vt.process_bytes(bytes);
        let osc7_cwd = events.osc7_cwd;
        let clipboard_text = events.clipboard_text;
        let pane_title = events.pane_title;
        let mouse_mode_changed = events.mouse_mode_changed;
        if events.dirty {
            ls.dirty = true;
            ls.last_output = now_inst;
            ls.inspect_dirty = true;
            ls.checkpoint_dirty = true;
            self.last_activity = now_inst;
        }
        if !events.pty_replies.is_empty() {
            if let Some(ref pty) = ls.pty {
                for reply in events.pty_replies {
                    let _ = pty.write_user_input(&reply);
                }
            }
        }

        let now = now_unix_secs();
        let mut persist_tab: Option<(WindowId, TabId)> = None;
        let mut notify_window: Option<WindowId> = None;
        let mut owner_tab_and_win: Option<(TabId, WindowId)> = None;

        if let Some(tab_id) = self.find_tab_by_split_cached(split_id) {
            let wid = self.tab_window.get(&tab_id).cloned();
            if clipboard_text.is_some() {
                if let Some(ref w) = wid {
                    owner_tab_and_win = Some((tab_id.clone(), w.clone()));
                }
            }
            if let Some(tab) = self.tabs.get_mut(&tab_id) {
                tab.last_output_at = now;
                // Do not let remote SSH shells overwrite local split CWD via OSC 7.
                if let Some(new_cwd) = osc7_cwd {
                    if let Some(leaf) = tab.root.leaf_mut(split_id) {
                        if leaf.ssh.is_none() && leaf.cwd != new_cwd {
                            leaf.cwd = new_cwd;
                            if let Some(ref w) = wid {
                                persist_tab = Some((w.clone(), tab_id.clone()));
                            }
                            notify_window = wid.clone();
                        }
                    }
                }
                if let Some(next_title) = pane_title {
                    if let Some(leaf) = tab.root.leaf_mut(split_id) {
                        if leaf.pane_title != next_title {
                            leaf.pane_title = next_title;
                            notify_window = wid.clone();
                        }
                    }
                }
            }
            if mouse_mode_changed && notify_window.is_none() {
                notify_window = wid;
            }
        }

        if let Some((wid, tid)) = persist_tab {
            self.persist_single_tab(&wid, &tid);
        }

        if let Some(wid) = notify_window {
            let targets: Vec<(u64, u16, u16)> = self
                .clients
                .values()
                .filter(|c| c.window_id.as_ref() == Some(&wid))
                .map(|c| (c.id, c.cols, c.rows))
                .collect();
            for (cid, cols, rows) in targets {
                let snap = self.build_ui_snapshot(&wid, cols, rows);
                self.try_send_to_client(cid, ServerMsg::StateDelta(Box::new(snap)));
            }
        }

        // Scope OSC 52 clipboard writes strictly to clients currently viewing this split's active tab.
        if let Some(text) = clipboard_text {
            if let Some((tab_id, wid)) = owner_tab_and_win {
                let is_active_in_window = self
                    .windows
                    .get(&wid)
                    .is_some_and(|w| w.active_tab == tab_id);
                if is_active_in_window {
                    let target_cids: Vec<u64> = self
                        .clients
                        .values()
                        .filter(|c| c.interactive && c.window_id.as_ref() == Some(&wid))
                        .map(|c| c.id)
                        .collect();
                    for cid in target_cids {
                        self.try_send_to_client(
                            cid,
                            ServerMsg::ClipboardText { text: text.clone() },
                        );
                    }
                }
            }
        }
    }

    pub async fn handle_pty_exited(&mut self, split_id: &SplitId, pty_id: PtyId) {
        // Ignore stale exit notifications from reaped/replaced PTYs (e.g. after cold-archive + restore).
        if !self
            .live_splits
            .get(split_id)
            .is_some_and(|ls| ls.pty_id == pty_id)
        {
            return;
        }
        self.live_splits.remove(split_id);

        let Some(tab_id) = self.find_tab_by_split(split_id) else {
            self.split_tab.remove(split_id);
            return;
        };
        self.split_tab.remove(split_id);
        let Some(win_id) = self.tab_window.get(&tab_id).cloned() else {
            return;
        };
        let Some(mut tab) = self.tabs.get(&tab_id).cloned() else {
            return;
        };

        // Never destroy splits or tabs that were already demoted to ColdArchived.
        if matches!(tab.lifecycle, TabLifecycle::ColdArchived { .. }) {
            return;
        }

        if tab.root.leaf_count() > 1 {
            if let RemoveResult::Removed { next_focus } = tab.root.remove_leaf(split_id) {
                tab.focused_split = next_focus;
                if tab.zoomed_split.as_ref() == Some(split_id) {
                    tab.zoomed_split = None;
                }
                let is_archived = tab.is_archived();
                self.tabs.insert(tab_id.clone(), tab);
                if is_archived {
                    if let Some(t) = self.tabs.get(&tab_id) {
                        let _ = self.store.upsert_tab_and_splits(&win_id, t, 0);
                    }
                    self.broadcast_all_windows().await;
                } else {
                    let (cols, rows) = self.window_dimensions(&win_id);
                    self.resize_tab_splits(&tab_id, cols, rows);
                    self.mark_tab_full_redraw(&tab_id);
                    self.persist_window_and_tabs(&win_id);
                    self.broadcast_window_state(&win_id).await;
                }
            }
            return;
        }

        // Single split exited: close tab.
        let was_archived = tab.is_archived();
        self.tabs.remove(&tab_id);
        self.tab_window.remove(&tab_id);
        self.tab_focus_seq.remove(&tab_id);
        self.sync_typing_tabs.remove(&tab_id);
        let _ = self.store.delete_tab(&tab_id);

        let mut old_idx = None;
        let mut was_active = false;
        let mut is_empty = false;
        if let Some(win) = self.windows.get_mut(&win_id) {
            old_idx = win.tabs.iter().position(|t| t == &tab_id);
            was_active = win.active_tab == tab_id;
            win.tabs.retain(|t| t != &tab_id);
            is_empty = win.tabs.is_empty();
            if was_active && is_empty && was_archived {
                win.active_tab = TabId::from("");
            }
        }
        let became_empty = was_active && is_empty && !was_archived;
        if became_empty {
            self.clear_stale_previous_tab(&win_id, &tab_id, None);
            self.close_empty_window(&win_id).await;
            return;
        }
        let active_changed = if was_active && !is_empty {
            let next_active = self.pick_next_active_tab_after_removal(&win_id, &tab_id, old_idx);
            if let Some(tid) = next_active {
                if let Some(win) = self.windows.get_mut(&win_id) {
                    win.active_tab = tid.clone();
                }
                self.clear_stale_previous_tab(&win_id, &tab_id, Some(&tid));
                self.touch_tab_mru(&tid);
                if let Some(t) = self.tabs.get_mut(&tid) {
                    t.last_focused_at = now_unix_secs();
                }
            } else {
                self.clear_stale_previous_tab(&win_id, &tab_id, None);
            }
            true
        } else {
            self.clear_stale_previous_tab(&win_id, &tab_id, None);
            was_active && is_empty && was_archived
        };
        if active_changed {
            self.activate_and_hydrate_window_tab(&win_id);
        }
        self.persist_window_and_tabs(&win_id);
        if was_archived {
            self.broadcast_all_windows().await;
        } else {
            self.broadcast_window_state(&win_id).await;
        }
    }

    pub async fn apply_inspection_result(
        &mut self,
        split_id: &SplitId,
        pty_id: PtyId,
        inspection: ProcessInspection,
    ) -> bool {
        // Ignore stale inspection results from closed/cold-archived/replaced PTYs.
        let Some(ls) = self.live_splits.get_mut(split_id) else {
            return false;
        };
        if ls.pty_id != pty_id || ls.pty.is_none() {
            return false;
        }
        ls.has_fg_process = !inspection.is_idle || inspection.ssh.is_some();

        let Some(tab_id) = self.find_tab_by_split_cached(split_id) else {
            return false;
        };
        let Some(win_id) = self.tab_window.get(&tab_id).cloned() else {
            return false;
        };
        let Some(tab) = self.tabs.get_mut(&tab_id) else {
            return false;
        };
        if matches!(tab.lifecycle, TabLifecycle::ColdArchived { .. }) {
            return false;
        }
        let is_archived = tab.is_archived();
        let Some(leaf) = tab.root.leaf_mut(split_id) else {
            return false;
        };

        let mut changed = false;
        if leaf.process_name != inspection.process_name {
            leaf.process_name = inspection.process_name;
            changed = true;
        }
        if let Some(cwd) = inspection.cwd {
            // Only overwrite cwd as fallback when shell is idle or cwd was empty.
            if (inspection.is_idle || leaf.cwd.as_os_str().is_empty()) && leaf.cwd != cwd {
                leaf.cwd = cwd;
                changed = true;
            }
        }
        // Preserve pending_reconnect_cmd ssh label until user clears it or reconnects.
        if leaf.pending_reconnect_cmd.is_none() && leaf.ssh != inspection.ssh {
            leaf.ssh = inspection.ssh;
            changed = true;
        }

        if changed {
            if is_archived {
                if let Some(t) = self.tabs.get(&tab_id) {
                    let _ = self.store.upsert_tab_and_splits(&win_id, t, 0);
                }
                self.broadcast_all_windows().await;
            } else {
                self.persist_single_tab(&win_id, &tab_id);
                self.broadcast_window_state(&win_id).await;
            }
        }
        changed
    }

    pub async fn flush_dirty_grids(&mut self) {
        // First retry pending StateDelta for any client that previously hit backpressure.
        let pending_state_clients: Vec<(u64, WindowId, u16, u16)> = self
            .clients
            .values()
            .filter(|c| c.needs_state_delta)
            .filter_map(|c| {
                let wid = c.window_id.as_ref()?;
                self.windows
                    .contains_key(wid)
                    .then_some((c.id, wid.clone(), c.cols, c.rows))
            })
            .collect();
        for (cid, wid, cols, rows) in pending_state_clients {
            let snap = self.build_ui_snapshot(&wid, cols, rows);
            if let Some(client) = self.clients.get_mut(&cid) {
                client.needs_state_delta = false;
            }
            self.try_send_to_client(cid, ServerMsg::StateDelta(Box::new(snap)));
        }

        // Compute visible splits per attached client and the global set of visible splits.
        let mut client_visible: Vec<(u64, Vec<SplitId>, bool)> = Vec::new();
        let mut all_visible: HashSet<SplitId> = HashSet::new();
        let mut force_full_splits: HashSet<SplitId> = HashSet::new();

        for (&cid, client) in &self.clients {
            let Some(ref wid) = client.window_id else {
                continue;
            };
            let Some(win) = self.windows.get(wid) else {
                continue;
            };
            let Some(tab) = self.tabs.get(&win.active_tab) else {
                continue;
            };
            let visible: Vec<SplitId> = if let Some(ref z) = tab.zoomed_split {
                if tab.root.contains_leaf(z) {
                    vec![z.clone()]
                } else {
                    tab.root.leaves().into_iter().map(|l| l.id.clone()).collect()
                }
            } else {
                tab.root.leaves().into_iter().map(|l| l.id.clone()).collect()
            };
            for sid in &visible {
                all_visible.insert(sid.clone());
                if client.needs_full_sync {
                    force_full_splits.insert(sid.clone());
                }
            }
            client_visible.push((cid, visible, client.needs_full_sync));
        }

        if all_visible.is_empty() {
            return;
        }

        // Extract damage ONLY for splits currently visible to at least one attached client.
        let now = std::time::Instant::now();
        let mut split_msgs: HashMap<SplitId, ServerMsg> = HashMap::new();
        for sid in all_visible {
            if let Some(ls) = self.live_splits.get_mut(&sid) {
                let need_full = ls.force_full || force_full_splits.contains(&sid);
                if !ls.dirty && !need_full {
                    continue;
                }
                if !need_full && ls.vt.sync_update_deadline(now).is_some() {
                    continue;
                }
                if let Some(msg) = ls.vt.extract_damage(&sid, need_full) {
                    split_msgs.insert(sid, msg);
                }
                ls.dirty = false;
                ls.force_full = false;
            }
        }

        if split_msgs.is_empty() {
            return;
        }

        let single_client = client_visible.len() == 1;
        let mut dead_clients = Vec::new();
        for (cid, visible_splits, had_full_sync) in client_visible {
            let mut hit_full = false;
            let mut closed = false;
            if let Some(client) = self.clients.get(&cid) {
                for sid in &visible_splits {
                    let msg_opt = if single_client {
                        split_msgs.remove(sid)
                    } else {
                        split_msgs.get(sid).cloned()
                    };
                    if let Some(msg) = msg_opt {
                        match client.tx.try_send(msg) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                // Mark client for full resync on a future tick so incremental
                                // damage loss never permanently corrupts the screen.
                                hit_full = true;
                                break;
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                closed = true;
                                break;
                            }
                        }
                    }
                }
            }
            if closed {
                dead_clients.push(cid);
            } else if let Some(client) = self.clients.get_mut(&cid) {
                if hit_full {
                    client.needs_full_sync = true;
                } else if had_full_sync {
                    client.needs_full_sync = false;
                }
            }
        }

        let mut interactive_closed = false;
        for cid in dead_clients {
            if let Some(c) = self.clients.remove(&cid) {
                if c.interactive {
                    interactive_closed = true;
                }
            }
        }
        if interactive_closed {
            self.checkpoint_all_scrollbacks();
        }
    }

    async fn send_full_active_grid_to_client(&mut self, client_id: u64) {
        let Some(win_id) = self
            .clients
            .get(&client_id)
            .and_then(|c| c.window_id.clone())
        else {
            return;
        };
        if let Some(active_tab) = self.windows.get(&win_id).map(|w| w.active_tab.clone()) {
            self.mark_tab_full_redraw(&active_tab);
        }
        self.flush_dirty_grids().await;
    }

    fn tab_has_live_busy_split(&self, tab: &Tab) -> bool {
        tab.root.leaves().into_iter().any(|leaf| {
            self.live_splits
                .get(&leaf.id)
                .is_some_and(|ls| ls.pty.is_some() && (ls.has_fg_process || leaf.ssh.is_some()))
        })
    }

    /// Runs Two-Tier Auto-Archive and Warm -> Cold demotion at `now`.
    pub fn run_auto_archive_sweep(&mut self, now: i64) -> Vec<WindowId> {
        if !self.config.archive.enabled {
            return Vec::new();
        }
        let timeout = self.config.archive.idle_timeout_secs() as i64;
        let mut affected_windows = HashSet::new();

        // 1. Check Active unpinned tabs for archiving.
        let active_tab_ids: Vec<TabId> = self
            .tabs
            .values()
            .filter(|t| t.lifecycle == TabLifecycle::Active && !t.pinned)
            .map(|t| t.id.clone())
            .collect();

        for tid in active_tab_ids {
            let Some(tab) = self.tabs.get(&tid) else {
                continue;
            };
            let last_activity = tab.last_focused_at.max(tab.last_output_at);
            if now.saturating_sub(last_activity) < timeout {
                continue;
            }
            if let Some(wid) = self.archive_tab_internal(&tid, now) {
                affected_windows.insert(wid);
            }
        }

        // 2. Check WarmArchived tabs for Warm -> Cold demotion when processes exit & go idle.
        let warm_ids: Vec<TabId> = self
            .tabs
            .values()
            .filter(|t| matches!(t.lifecycle, TabLifecycle::WarmArchived { .. }))
            .map(|t| t.id.clone())
            .collect();

        for tid in warm_ids {
            let Some(tab) = self.tabs.get(&tid) else {
                continue;
            };
            let any_busy = self.tab_has_live_busy_split(tab);
            if !any_busy && (now.saturating_sub(tab.last_output_at) >= timeout) {
                if let Some(wid) = self.demote_to_cold(&tid, now) {
                    affected_windows.insert(wid);
                }
            }
        }

        affected_windows.into_iter().collect()
    }

    fn archive_tab_internal(&mut self, tid: &TabId, now: i64) -> Option<WindowId> {
        let tab = self.tabs.get(tid)?.clone();
        if tab.pinned || tab.is_archived() {
            return None;
        }
        let win_id = self.tab_window.get(tid)?.clone();
        self.sync_typing_tabs.remove(tid);

        let any_busy = self.tab_has_live_busy_split(&tab);

        let mut old_idx = None;
        let mut was_active = false;
        let mut is_empty = false;
        if let Some(win) = self.windows.get_mut(&win_id) {
            old_idx = win.tabs.iter().position(|t| t == tid);
            was_active = win.active_tab == *tid;
            win.tabs.retain(|t| t != tid);
            is_empty = win.tabs.is_empty();
            if was_active && is_empty {
                win.active_tab = TabId::from("");
            }
        }

        if was_active && !is_empty {
            let next_active = self.pick_next_active_tab_after_removal(&win_id, tid, old_idx);
            if let Some(next_tid) = next_active {
                if let Some(win) = self.windows.get_mut(&win_id) {
                    win.active_tab = next_tid.clone();
                }
                self.clear_stale_previous_tab(&win_id, tid, Some(&next_tid));
                self.touch_tab_mru(&next_tid);
                if let Some(t) = self.tabs.get_mut(&next_tid) {
                    t.last_focused_at = now;
                }
            } else {
                self.clear_stale_previous_tab(&win_id, tid, None);
            }
        } else {
            self.clear_stale_previous_tab(&win_id, tid, None);
        }

        if any_busy {
            // Tier 2: Warm Archive (keep PTYs alive in daemon).
            if let Some(t) = self.tabs.get_mut(tid) {
                t.lifecycle = TabLifecycle::WarmArchived { archived_at: now };
            }
            if let Some(t) = self.tabs.get(tid) {
                let _ = self.store.upsert_tab_and_splits(&win_id, t, 0);
            }
            if let Some(w) = self.windows.get(&win_id) {
                let pos = self
                    .window_order
                    .iter()
                    .position(|id| id == &win_id)
                    .unwrap_or(0);
                let _ = self.store.upsert_window(w, pos);
            }
        } else {
            self.demote_to_cold(tid, now);
        }

        Some(win_id)
    }

    fn demote_to_cold(&mut self, tid: &TabId, now: i64) -> Option<WindowId> {
        let win_id = self.tab_window.get(tid)?.clone();
        if self.previous_tab.get(&win_id) == Some(tid) {
            self.previous_tab.remove(&win_id);
        }
        self.sync_typing_tabs.remove(tid);

        // Update lifecycle and upsert splits first so split rows exist before scrollback updates.
        if let Some(t) = self.tabs.get_mut(tid) {
            t.lifecycle = TabLifecycle::ColdArchived { archived_at: now };
            for leaf in t.root.leaves_mut() {
                leaf.pty_id = None;
            }
        }
        if let Some(t) = self.tabs.get(tid) {
            let _ = self.store.upsert_tab_and_splits(&win_id, t, 0);
        }

        // Save primary scrollback (never overwrite with an empty alt-screen grid) and reap PTYs.
        let tab_clone = self.tabs.get(tid)?.clone();
        let max_lines = self.config.archive.scrollback_lines;
        let mut freed_any = false;
        for leaf in tab_clone.root.leaves() {
            self.split_tab.remove(&leaf.id);
            if let Some(ls) = self.live_splits.remove(&leaf.id) {
                freed_any = true;
                if !ls.vt.in_alt_screen() {
                    let snap = ls.vt.snapshot_scrollback(max_lines);
                    let _ = self.store.save_split_scrollback(&leaf.id, &snap);
                }
                if let Some(pty) = ls.pty {
                    pty.send_sighup();
                }
            }
        }
        if freed_any {
            maybe_malloc_trim();
        }

        if let Some(w) = self.windows.get(&win_id) {
            let pos = self
                .window_order
                .iter()
                .position(|id| id == &win_id)
                .unwrap_or(0);
            let _ = self.store.upsert_window(w, pos);
        }
        Some(win_id)
    }

    pub fn has_pending_client_sync(&self) -> bool {
        self.clients.values().any(|c| {
            c.needs_state_delta
                || (c.needs_full_sync
                    && c.window_id
                        .as_ref()
                        .and_then(|wid| self.windows.get(wid))
                        .is_some_and(|w| self.tabs.contains_key(&w.active_tab)))
        })
    }

    pub fn next_sync_flush_deadline(
        &mut self,
        now: std::time::Instant,
    ) -> Option<std::time::Instant> {
        self.live_splits
            .values_mut()
            .filter(|ls| ls.dirty)
            .filter_map(|ls| ls.vt.sync_update_deadline(now))
            .min()
    }

    pub fn checkpoint_all_scrollbacks(&mut self) {
        let max_lines = self.config.archive.scrollback_lines;
        let window_ids: Vec<WindowId> = self.window_order.clone();
        for wid in window_ids {
            self.persist_window_and_tabs(&wid);
        }
        for (sid, ls) in &mut self.live_splits {
            if !ls.checkpoint_dirty || ls.vt.in_alt_screen() {
                continue;
            }
            let snap = ls.vt.snapshot_scrollback(max_lines);
            match self.store.save_split_scrollback(sid, &snap) {
                Ok(true) => {
                    ls.checkpoint_dirty = false;
                }
                Ok(false) => {}
                Err(err) => {
                    warn!(split = %sid, "failed to checkpoint scrollback: {err}");
                }
            }
        }
    }

    pub fn sighup_all_ptys(&mut self) {
        for (_sid, ls) in self.live_splits.drain() {
            if let Some(pty) = ls.pty {
                pty.send_sighup();
            }
        }
    }

    pub fn run_retention_sweep(&mut self) -> usize {
        if let Some(ret_secs) = self.config.archive.retention_secs() {
            let now = now_unix_secs();
            let cutoff = now.saturating_sub(ret_secs as i64);
            match self.store.sweep_expired_cold_archives_at(now, ret_secs as i64) {
                Ok(n) if n > 0 => {
                    info!("retention sweeper removed {n} expired cold tabs");
                    let expired_ids: Vec<TabId> = self
                        .tabs
                        .values()
                        .filter(|t| {
                            !t.pinned
                                && t.favorite_id.is_none()
                                && matches!(
                                    t.lifecycle,
                                    TabLifecycle::ColdArchived { archived_at } if archived_at < cutoff
                                )
                        })
                        .map(|t| t.id.clone())
                        .collect();
                    for tid in expired_ids {
                        self.tabs.remove(&tid);
                        self.tab_window.remove(&tid);
                        self.sync_typing_tabs.remove(&tid);
                    }
                    return n;
                }
                Ok(_) => {}
                Err(err) => warn!("retention sweep error: {err}"),
            }
        }
        0
    }

    pub async fn reload_config(&mut self) -> std::result::Result<(), String> {
        let new_config = match ccore::config_store::read_config() {
            Ok(Some(raw)) => match Config::from_toml_str(&raw) {
                Ok(cfg) => cfg,
                Err(err) => {
                    let msg = format!("Config reload failed (keeping previous config): {err}");
                    warn!("{msg}");
                    let cids: Vec<u64> = self
                        .clients
                        .values()
                        .filter(|c| c.interactive)
                        .map(|c| c.id)
                        .collect();
                    for cid in cids {
                        self.notify_client(cid, NoticeLevel::Error, &msg).await;
                    }
                    return Err(msg);
                }
            },
            Ok(None) => Config::default(),
            Err(err) => {
                let msg = format!("Config reload failed (keeping previous config): {err}");
                warn!("{msg}");
                let cids: Vec<u64> = self
                    .clients
                    .values()
                    .filter(|c| c.interactive)
                    .map(|c| c.id)
                    .collect();
                for cid in cids {
                    self.notify_client(cid, NoticeLevel::Error, &msg).await;
                }
                return Err(msg);
            }
        };

        let layout_changed = self.config.tab_bar_position != new_config.tab_bar_position
            || self.config.tab_bar_width != new_config.tab_bar_width
            || self.config.padding != new_config.padding;
        self.config = new_config;
        self.pending_archive_secs = Some(self.config.archive.idle_timeout_secs().clamp(1, 60));
        self.ssh_hosts = if self.config.ssh.index_ssh_config_in_switcher {
            ccore::ssh_config::list_ssh_host_aliases()
        } else {
            Vec::new()
        };

        if layout_changed {
            self.apply_tab_bar_layout_change().await;
        }

        self.broadcast_config_updated();
        self.broadcast_all_windows().await;
        Ok(())
    }

    fn try_send_to_client(&mut self, client_id: u64, msg: ServerMsg) {
        let is_state_delta = matches!(msg, ServerMsg::StateDelta(_));
        let outcome = if let Some(client) = self.clients.get(&client_id) {
            client.tx.try_send(msg)
        } else {
            return;
        };
        match outcome {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                if let Some(client) = self.clients.get_mut(&client_id) {
                    if is_state_delta {
                        client.needs_state_delta = true;
                    } else {
                        client.needs_full_sync = true;
                    }
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                if let Some(c) = self.clients.remove(&client_id) {
                    if c.interactive {
                        self.checkpoint_all_scrollbacks();
                    }
                }
            }
        }
    }

    pub async fn broadcast_window_state(&mut self, win_id: &WindowId) {
        self.broadcast_window_state_except(win_id, None).await;
    }

    async fn broadcast_window_state_except(
        &mut self,
        win_id: &WindowId,
        skip_client_id: Option<u64>,
    ) {
        if !self.windows.contains_key(win_id) {
            return;
        }
        let targets: Vec<(u64, u16, u16)> = self
            .clients
            .values()
            .filter(|c| {
                c.window_id.as_ref() == Some(win_id) && Some(c.id) != skip_client_id
            })
            .map(|c| (c.id, c.cols, c.rows))
            .collect();
        for (cid, cols, rows) in targets {
            let snap = self.build_ui_snapshot(win_id, cols, rows);
            self.try_send_to_client(cid, ServerMsg::StateDelta(Box::new(snap)));
        }
    }

    pub async fn broadcast_all_windows(&mut self) {
        let targets: Vec<(u64, WindowId, u16, u16)> = self
            .clients
            .values()
            .filter_map(|c| {
                let wid = c.window_id.as_ref()?;
                self.windows
                    .contains_key(wid)
                    .then_some((c.id, wid.clone(), c.cols, c.rows))
            })
            .collect();
        for (cid, wid, cols, rows) in targets {
            let snap = self.build_ui_snapshot(&wid, cols, rows);
            self.try_send_to_client(cid, ServerMsg::StateDelta(Box::new(snap)));
        }
    }

    async fn notify_client(&mut self, client_id: u64, level: NoticeLevel, text: &str) {
        self.try_send_to_client(
            client_id,
            ServerMsg::Notification {
                level,
                text: text.to_string(),
            },
        );
    }

    pub fn focused_split_inspect_targets(&mut self) -> Vec<InspectTarget> {
        let mut focused_ids = HashSet::new();
        for client in self.clients.values() {
            if let Some(ref wid) = client.window_id {
                if let Some(win) = self.windows.get(wid) {
                    if let Some(tab) = self.tabs.get(&win.active_tab) {
                        focused_ids.insert(tab.focused_split.clone());
                    }
                }
            }
        }
        let now = std::time::Instant::now();
        let refresh_interval = std::time::Duration::from_secs(5);
        focused_ids
            .into_iter()
            .filter_map(|sid| {
                let ls = self.live_splits.get_mut(&sid)?;
                let pty = ls.pty.as_ref()?;
                let fg_pgid = pty.foreground_pgid();
                let unchanged = ls.last_inspected_fg_pgid == Some(fg_pgid)
                    && !ls.inspect_dirty
                    && ls
                        .last_inspected_at
                        .is_some_and(|t| now.saturating_duration_since(t) < refresh_interval);
                if unchanged {
                    return None;
                }
                ls.last_inspected_fg_pgid = Some(fg_pgid);
                ls.last_inspected_at = Some(now);
                ls.inspect_dirty = false;
                Some(InspectTarget {
                    split_id: sid.0,
                    pty_id: ls.pty_id.0,
                    master_fd: pty.master_fd_clone(),
                    child_pid: pty.child_pid,
                    shell_pgid: pty.shell_pgid,
                })
            })
            .collect()
    }

    pub fn background_split_inspect_targets(&mut self) -> Vec<InspectTarget> {
        let mut focused = HashSet::new();
        for client in self.clients.values() {
            if let Some(ref wid) = client.window_id {
                if let Some(win) = self.windows.get(wid) {
                    if let Some(tab) = self.tabs.get(&win.active_tab) {
                        focused.insert(tab.focused_split.clone());
                    }
                }
            }
        }
        let now = std::time::Instant::now();
        let busy_refresh = std::time::Duration::from_secs(15);
        self.live_splits
            .iter_mut()
            .filter(|(sid, _)| !focused.contains(*sid))
            .filter_map(|(sid, ls)| {
                let pty = ls.pty.as_ref()?;
                let fg_pgid = pty.foreground_pgid();
                let is_idle_shell = fg_pgid == pty.shell_pgid;
                let unchanged = ls.last_inspected_fg_pgid == Some(fg_pgid)
                    && !ls.inspect_dirty
                    && (is_idle_shell
                        || ls
                            .last_inspected_at
                            .is_some_and(|t| now.saturating_duration_since(t) < busy_refresh));
                if unchanged {
                    return None;
                }
                ls.last_inspected_fg_pgid = Some(fg_pgid);
                ls.last_inspected_at = Some(now);
                ls.inspect_dirty = false;
                Some(InspectTarget {
                    split_id: sid.0.clone(),
                    pty_id: ls.pty_id.0,
                    master_fd: pty.master_fd_clone(),
                    child_pid: pty.child_pid,
                    shell_pgid: pty.shell_pgid,
                })
            })
            .collect()
    }
}

fn count_blueprint_leaves(node: &BlueprintNode) -> usize {
    match node {
        BlueprintNode::Leaf { .. } => 1,
        BlueprintNode::Branch { first, second, .. } => {
            count_blueprint_leaves(first) + count_blueprint_leaves(second)
        }
    }
}

fn shorten_home_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(home_path) = ccore::host_info::home_dir() {
        let home = home_path.to_string_lossy();
        if !home.is_empty() {
            if raw == home {
                return "~".to_string();
            }
            if let Some(rest) = raw.strip_prefix(home.as_ref()) {
                if rest.starts_with('/') {
                    return format!("~{rest}");
                }
            }
        }
    }
    raw.into_owned()
}

fn dir_basename(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "shell".to_string())
}

fn preview_from_split_node(node: &SplitNode, focused: &SplitId) -> PreviewNode {
    match node {
        SplitNode::Branch {
            axis,
            ratio,
            first,
            second,
        } => PreviewNode::Branch {
            axis: *axis,
            ratio: *ratio,
            first: Box::new(preview_from_split_node(first, focused)),
            second: Box::new(preview_from_split_node(second, focused)),
        },
        SplitNode::Leaf(leaf) => {
            let ssh_alias = leaf.ssh.as_ref().map(|s| s.alias.clone());
            let label = ssh_alias
                .clone()
                .or_else(|| {
                    (!leaf.process_name.is_empty()).then(|| leaf.process_name.clone())
                })
                .unwrap_or_else(|| dir_basename(&leaf.cwd));
            PreviewNode::Leaf {
                label,
                cwd: shorten_home_path(&leaf.cwd),
                ssh_alias,
                focused: &leaf.id == focused,
            }
        }
    }
}

fn preview_from_blueprint(node: &BlueprintNode) -> PreviewNode {
    match node {
        BlueprintNode::Branch {
            axis,
            ratio,
            first,
            second,
        } => PreviewNode::Branch {
            axis: *axis,
            ratio: *ratio,
            first: Box::new(preview_from_blueprint(first)),
            second: Box::new(preview_from_blueprint(second)),
        },
        BlueprintNode::Leaf { cwd, startup_cmd } => {
            let ssh_alias = startup_cmd
                .as_ref()
                .and_then(|argv| parse_ssh_argv(argv))
                .map(|ctx| ctx.alias);
            let label = ssh_alias
                .clone()
                .or_else(|| {
                    startup_cmd
                        .as_ref()
                        .and_then(|cmd| cmd.first())
                        .and_then(|s| Path::new(s).file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                })
                .unwrap_or_else(|| dir_basename(cwd));
            PreviewNode::Leaf {
                label,
                cwd: shorten_home_path(cwd),
                ssh_alias,
                focused: false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termul_core::{Axis, SshContext};
    use termul_proto::ClientMsg;

    fn make_test_state(store: Store, cfg: Config) -> ServerState {
        let (tx, _rx) = mpsc::channel(64);
        ServerState::new(store, cfg, tx).unwrap()
    }

    fn register_client(
        state: &mut ServerState,
        cap: usize,
    ) -> (u64, mpsc::Receiver<ServerMsg>) {
        let cid = state.alloc_client_id();
        let (tx, rx) = mpsc::channel(cap);
        state.clients.insert(
            cid,
            ClientSession {
                id: cid,
                window_id: None,
                cols: 80,
                rows: 24,
                tx,
                interactive: false,
                needs_full_sync: false,
                needs_state_delta: false,
            },
        );
        (cid, rx)
    }

    #[tokio::test]
    async fn restore_on_reboot_false_preserves_favorites_without_unique_conflict() {
        let dir = std::env::temp_dir().join(format!(
            "termul-state-norestore-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("state.db");

        {
            let store = Store::open_for_test(&db).unwrap();
            let mut state = make_test_state(store, Config::default());
            let fav = FavoriteBlueprint {
                id: FavoriteId::from("fav-keep"),
                name: "saved-fav".to_string(),
                layout: BlueprintNode::Leaf {
                    cwd: PathBuf::from("/tmp"),
                    startup_cmd: None,
                },
                created_at: 100,
            };
            state.store.upsert_favorite(&fav).unwrap();
            state.sighup_all_ptys();
        }

        let mut cfg = Config::default();
        cfg.persistence.restore_on_reboot = false;
        let store2 = Store::open_for_test(&db).unwrap();
        let mut state2 = make_test_state(store2, cfg);
        assert_eq!(state2.windows.len(), 1);
        assert!(state2.favorites.contains_key(&FavoriteId::from("fav-keep")));
        state2.sighup_all_ptys();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reboot_demotes_warm_archived_tabs_and_refreshes_active_timestamps() {
        let mut store = Store::open_in_memory().unwrap();
        let win_id = WindowId::from("w1");
        let old_ts = now_unix_secs() - 10_000;

        let active_tab = Tab {
            id: TabId::from("t_active"),
            title_override: Some("active".into()),
            pinned: false,
            favorite_id: None,
            lifecycle: TabLifecycle::Active,
            root: SplitNode::Leaf(SplitLeaf::new(SplitId::from("s_active"), PathBuf::from("/tmp"))),
            focused_split: SplitId::from("s_active"),
            zoomed_split: None,
            last_focused_at: old_ts,
            last_output_at: old_ts,
        };
        let mut warm_leaf = SplitLeaf::new(SplitId::from("s_warm"), PathBuf::from("/tmp"));
        warm_leaf.ssh = Some(SshContext {
            alias: "prod-db".into(),
            user: None,
            jump_host: None,
            raw_command: vec!["ssh".into(), "prod-db".into()],
        });
        let warm_tab = Tab {
            id: TabId::from("t_warm"),
            title_override: Some("warm".into()),
            pinned: false,
            favorite_id: None,
            lifecycle: TabLifecycle::WarmArchived {
                archived_at: old_ts,
            },
            root: SplitNode::Leaf(warm_leaf),
            focused_split: SplitId::from("s_warm"),
            zoomed_split: None,
            last_focused_at: old_ts,
            last_output_at: old_ts,
        };

        let win = Window {
            id: win_id.clone(),
            name: "main".into(),
            active_tab: active_tab.id.clone(),
            tabs: vec![active_tab.id.clone()],
        };
        store.upsert_window(&win, 0).unwrap();
        store.upsert_tab_and_splits(&win_id, &active_tab, 0).unwrap();
        store.upsert_tab_and_splits(&win_id, &warm_tab, 1).unwrap();

        let mut cfg = Config::default();
        cfg.archive.idle_timeout = "60s".to_string();
        let mut state = make_test_state(store, cfg);

        // WarmArchived tab must be demoted to ColdArchived after reboot.
        assert!(matches!(
            state.tabs.get(&TabId::from("t_warm")).unwrap().lifecycle,
            TabLifecycle::ColdArchived { .. }
        ));
        // Active tab's focus timestamp must be refreshed so sweep does not immediately archive it.
        let archived = state.run_auto_archive_sweep(now_unix_secs());
        assert!(archived.is_empty());
        assert_eq!(
            state.tabs.get(&TabId::from("t_active")).unwrap().lifecycle,
            TabLifecycle::Active
        );
        state.sighup_all_ptys();
    }

    #[tokio::test]
    async fn cold_archive_multi_split_and_stale_pty_exited_do_not_destroy_splits() {
        let store = Store::open_in_memory().unwrap();
        let mut state = make_test_state(store, Config::default());
        let (cid, _rx) = register_client(&mut state, 64);

        state
            .handle_client_msg(
                cid,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 80,
                    rows: 24,
                    window: None,
                    create_if_missing: true,
                },
            )
            .await;

        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::Split(Axis::Horizontal)))
            .await;

        let win_id = state.window_order[0].clone();
        let tab_id = state.windows[&win_id].active_tab.clone();
        let split_ids: Vec<(SplitId, PtyId)> = state.tabs[&tab_id]
            .root
            .leaves()
            .into_iter()
            .map(|l| (l.id.clone(), state.live_splits[&l.id].pty_id))
            .collect();
        assert_eq!(split_ids.len(), 2);

        // Archive to Cold (idle splits)
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::ArchiveTab(Some(tab_id.clone()))))
            .await;
        assert!(matches!(
            state.tabs[&tab_id].lifecycle,
            TabLifecycle::ColdArchived { .. }
        ));

        // Delayed PtyExited from old PTYs must not strip splits from the ColdArchived tab.
        for (sid, old_pty) in &split_ids {
            state.handle_pty_exited(sid, *old_pty).await;
        }
        assert_eq!(state.tabs[&tab_id].root.leaf_count(), 2);

        // Restore tab (spawns fresh PTYs), then fire stale PtyExited with old PtyId -> must be ignored!
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::RestoreTab(tab_id.clone())))
            .await;
        assert_eq!(state.tabs[&tab_id].lifecycle, TabLifecycle::Active);
        for (sid, old_pty) in &split_ids {
            state.handle_pty_exited(sid, *old_pty).await;
        }
        assert_eq!(state.tabs[&tab_id].root.leaf_count(), 2);
        assert!(state.live_splits.contains_key(&split_ids[0].0));
        assert!(state.live_splits.contains_key(&split_ids[1].0));

        state.sighup_all_ptys();
    }

    #[tokio::test]
    async fn hello_version_mismatch_and_create_if_missing_false_and_oneshot() {
        let store = Store::open_in_memory().unwrap();
        let mut state = make_test_state(store, Config::default());

        // 1. Version mismatch
        let (c_bad, mut rx_bad) = register_client(&mut state, 16);
        state
            .handle_client_msg(
                c_bad,
                ClientMsg::Hello {
                    protocol_version: 999,
                    cols: 80,
                    rows: 24,
                    window: None,
                    create_if_missing: true,
                },
            )
            .await;
        assert_eq!(
            rx_bad.try_recv().unwrap(),
            ServerMsg::VersionMismatch {
                server_version: PROTOCOL_VERSION,
                client_version: 999,
            }
        );

        // 2. create_if_missing: false rejects unknown window without creating it
        let (c_att, mut rx_att) = register_client(&mut state, 16);
        state
            .handle_client_msg(
                c_att,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 80,
                    rows: 24,
                    window: Some("nonexistent".into()),
                    create_if_missing: false,
                },
            )
            .await;
        assert!(matches!(
            rx_att.try_recv().unwrap(),
            ServerMsg::ActionAck { ok: false, error: Some(_) }
        ));
        assert!(!state.windows.values().any(|w| w.name == "nonexistent"));

        // 3. OneShot creates a tab without registering as interactive or shrinking existing client
        let (c_one, mut rx_one) = register_client(&mut state, 16);
        state
            .handle_client_msg(
                c_one,
                ClientMsg::OneShot {
                    action: CommandAction::NewTab {
                        title: Some("cli-tab".into()),
                        cmd: None,
                    },
                },
            )
            .await;
        assert_eq!(
            rx_one.try_recv().unwrap(),
            ServerMsg::ActionAck {
                ok: true,
                error: None
            }
        );
        assert!(!state.clients[&c_one].interactive);

        state.sighup_all_ptys();
    }

    #[tokio::test]
    async fn slow_client_recovers_with_full_sync_after_channel_full() {
        let store = Store::open_in_memory().unwrap();
        let mut state = make_test_state(store, Config::default());
        let (cid, mut rx) = register_client(&mut state, 1);

        state
            .handle_client_msg(
                cid,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 40,
                    rows: 10,
                    window: None,
                    create_if_missing: true,
                },
            )
            .await;

        // Channel cap is 1 so Welcome fills it and GridDamage hits Full -> needs_full_sync = true.
        assert!(state.clients[&cid].needs_full_sync);

        // Drain Welcome so channel has room again, then flush -> must send full frame!
        assert!(matches!(rx.try_recv().unwrap(), ServerMsg::Welcome { .. }));
        state.flush_dirty_grids().await;
        assert!(!state.clients[&cid].needs_full_sync);
        match rx.try_recv().unwrap() {
            ServerMsg::GridDamage { clear_first, .. } => assert!(clear_first),
            other => panic!("expected GridDamage(clear_first=true), got {other:?}"),
        }

        state.sighup_all_ptys();
    }

    #[tokio::test]
    async fn osc52_clipboard_scoped_to_active_tab_window_and_pin_rejects_archived() {
        let store = Store::open_in_memory().unwrap();
        let mut state = make_test_state(store, Config::default());

        let (c1, mut rx1) = register_client(&mut state, 64);
        state
            .handle_client_msg(
                c1,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 80,
                    rows: 24,
                    window: Some("main".into()),
                    create_if_missing: true,
                },
            )
            .await;
        while rx1.try_recv().is_ok() {}

        let (c2, mut rx2) = register_client(&mut state, 64);
        state
            .handle_client_msg(
                c2,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 80,
                    rows: 24,
                    window: Some("other".into()),
                    create_if_missing: true,
                },
            )
            .await;
        while rx2.try_recv().is_ok() {}

        // Emit OSC 52 on main window's active split -> only c1 should receive ClipboardText, NOT c2.
        let main_win = state.windows.values().find(|w| w.name == "main").unwrap().id.clone();
        let main_tab = state.windows[&main_win].active_tab.clone();
        let main_split = state.tabs[&main_tab].focused_split.clone();
        let main_pty = state.live_splits[&main_split].pty_id;

        // base64("hello") = "aGVsbG8="
        state.handle_pty_output(&main_split, main_pty, b"\x1b]52;c;aGVsbG8=\x07");

        let mut c1_got_clip = false;
        while let Ok(msg) = rx1.try_recv() {
            if matches!(msg, ServerMsg::ClipboardText { ref text } if text == "hello") {
                c1_got_clip = true;
            }
        }
        assert!(c1_got_clip, "viewing client must receive OSC 52 clipboard");

        let mut c2_got_clip = false;
        while let Ok(msg) = rx2.try_recv() {
            if matches!(msg, ServerMsg::ClipboardText { .. }) {
                c2_got_clip = true;
            }
        }
        assert!(!c2_got_clip, "other window client must NOT receive OSC 52 clipboard");

        // Archive main_tab and verify TogglePin refuses archived tab.
        state
            .handle_client_msg(c1, ClientMsg::Action(CommandAction::ArchiveTab(Some(main_tab.clone()))))
            .await;
        state
            .handle_client_msg(c1, ClientMsg::Action(CommandAction::TogglePin(Some(main_tab.clone()))))
            .await;
        assert!(!state.tabs[&main_tab].pinned);

        state.sighup_all_ptys();
    }

    #[tokio::test]
    async fn window_crud_create_rename_switch_and_delete() {
        let store = Store::open_in_memory().unwrap();
        let mut state = make_test_state(store, Config::default());

        let (cid, mut rx) = register_client(&mut state, 64);
        state
            .handle_client_msg(
                cid,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 80,
                    rows: 24,
                    window: None,
                    create_if_missing: true,
                },
            )
            .await;
        while rx.try_recv().is_ok() {}

        // 1. Delete last remaining window -> rejected with Warn notification.
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::DeleteWindow {
                    window: None,
                    force: true,
                }),
            )
            .await;
        assert_eq!(state.windows.len(), 1);
        let mut saw_warn = false;
        while let Ok(msg) = rx.try_recv() {
            if matches!(msg, ServerMsg::Notification { level: NoticeLevel::Warning, .. }) {
                saw_warn = true;
            }
        }
        assert!(saw_warn, "deleting last window must notify warning");

        // 2. CreateWindow "work", reject duplicate "work".
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::CreateWindow {
                    name: "work".into(),
                }),
            )
            .await;
        assert_eq!(state.windows.len(), 2);
        let work_id = state.windows.values().find(|w| w.name == "work").unwrap().id.clone();
        assert_eq!(state.clients[&cid].window_id.as_ref(), Some(&work_id));

        let (oneshot1, mut os_rx1) = register_client(&mut state, 16);
        state
            .handle_client_msg(
                oneshot1,
                ClientMsg::OneShot {
                    action: CommandAction::CreateWindow {
                        name: "work".into(),
                    },
                },
            )
            .await;
        match os_rx1.try_recv().unwrap() {
            ServerMsg::ActionAck { ok, error } => {
                assert!(!ok);
                assert!(error.unwrap().contains("already exists"));
            }
            other => panic!("expected ActionAck error, got {other:?}"),
        }

        // 3. RenameWindow "work" -> "dev", reject collision with "main".
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::RenameWindow {
                    window: Some("work".into()),
                    new_name: "dev".into(),
                }),
            )
            .await;
        assert_eq!(state.windows[&work_id].name, "dev");

        let (oneshot2, mut os_rx2) = register_client(&mut state, 16);
        state
            .handle_client_msg(
                oneshot2,
                ClientMsg::OneShot {
                    action: CommandAction::RenameWindow {
                        window: Some("dev".into()),
                        new_name: "main".into(),
                    },
                },
            )
            .await;
        assert!(matches!(
            os_rx2.try_recv().unwrap(),
            ServerMsg::ActionAck { ok: false, .. }
        ));
        assert_eq!(state.windows[&work_id].name, "dev");

        // 4. Pin tab in "dev", verify DeleteWindow(force: false) refuses, then force: true succeeds & migrates client.
        let dev_tab = state.windows[&work_id].active_tab.clone();
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::TogglePin(Some(dev_tab))))
            .await;

        let (oneshot3, mut os_rx3) = register_client(&mut state, 16);
        state
            .handle_client_msg(
                oneshot3,
                ClientMsg::OneShot {
                    action: CommandAction::DeleteWindow {
                        window: Some("dev".into()),
                        force: false,
                    },
                },
            )
            .await;
        assert!(matches!(
            os_rx3.try_recv().unwrap(),
            ServerMsg::ActionAck { ok: false, .. }
        ));
        assert!(state.windows.contains_key(&work_id));

        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::DeleteWindow {
                    window: Some("dev".into()),
                    force: true,
                }),
            )
            .await;
        assert!(!state.windows.contains_key(&work_id));
        assert_eq!(state.windows.len(), 1);
        let main_id = state.windows.values().find(|w| w.name == "main").unwrap().id.clone();
        assert_eq!(state.clients[&cid].window_id.as_ref(), Some(&main_id));

        state.sighup_all_ptys();
    }

    #[tokio::test]
    async fn quit_last_session_closes_window_and_detaches_on_last_window() {
        let store = Store::open_in_memory().unwrap();
        let mut state = make_test_state(store, Config::default());

        let (cid, mut rx) = register_client(&mut state, 64);
        state
            .handle_client_msg(
                cid,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 100,
                    rows: 30,
                    window: None,
                    create_if_missing: true,
                },
            )
            .await;

        // Create a second window "work" (client switches to "work")
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::CreateWindow {
                    name: "work".into(),
                }),
            )
            .await;
        let main_id = state.windows.values().find(|w| w.name == "main").unwrap().id.clone();
        let work_id = state.windows.values().find(|w| w.name == "work").unwrap().id.clone();
        let work_tab = state.windows[&work_id].active_tab.clone();
        let work_split = state.tabs[&work_tab].focused_split.clone();
        let work_pty = state.live_splits[&work_split].pty_id;

        // Exit last PTY in "work" -> "work" closes and client migrates to "main", daemon stays alive
        state.handle_pty_exited(&work_split, work_pty).await;
        assert!(!state.windows.contains_key(&work_id));
        assert_eq!(state.windows.len(), 1);
        assert_eq!(state.clients[&cid].window_id.as_ref(), Some(&main_id));
        assert!(!state.shutdown_requested);

        // Close last active tab in "main" via CloseSplitOrTab -> "main" closes, client gets Detached, shutdown requested
        while rx.try_recv().is_ok() {}
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::CloseSplitOrTab { force: false }),
            )
            .await;
        assert!(state.windows.is_empty());
        assert!(state.shutdown_requested);
        let mut saw_detached = false;
        while let Ok(msg) = rx.try_recv() {
            if matches!(msg, ServerMsg::Detached) {
                saw_detached = true;
            }
        }
        assert!(saw_detached, "closing last window must send ServerMsg::Detached");
    }

    #[tokio::test]
    async fn set_tab_bar_position_updates_layout_for_all_four_sides() {
        use termul_core::{PaddingConfig, TabBarPosition};
        let store = Store::open_in_memory().unwrap();
        let mut state = make_test_state(store, Config::default());
        assert_eq!(state.config.tab_bar_position, TabBarPosition::Bottom);

        let (cid, mut rx) = register_client(&mut state, 64);
        state
            .handle_client_msg(
                cid,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 100,
                    rows: 30,
                    window: None,
                    create_if_missing: true,
                },
            )
            .await;
        let win_id = state.window_order[0].clone();
        let snap_bottom = state.build_ui_snapshot(&win_id, 100, 30);
        assert_eq!(snap_bottom.splits[0].rect, Rect::new(1, 0, 98, 28));

        for (pos, expected_rect) in [
            (TabBarPosition::Top, Rect::new(1, 1, 98, 28)),
            (TabBarPosition::Left, Rect::new(25, 0, 74, 29)),
            (TabBarPosition::Right, Rect::new(1, 0, 74, 29)),
            (TabBarPosition::Bottom, Rect::new(1, 0, 98, 28)),
        ] {
            while rx.try_recv().is_ok() {}
            state
                .handle_client_msg(
                    cid,
                    ClientMsg::Action(CommandAction::SetTabBarPosition(pos)),
                )
                .await;
            let snap = state.build_ui_snapshot(&win_id, 100, 30);
            assert_eq!(snap.splits[0].rect, expected_rect, "position {pos:?}");
            let mut saw_cfg = false;
            while let Ok(msg) = rx.try_recv() {
                if matches!(msg, ServerMsg::ConfigUpdated { ref config, .. } if config.tab_bar_position == pos)
                {
                    saw_cfg = true;
                }
            }
            assert!(saw_cfg, "expected ConfigUpdated for {pos:?}");
        }

        // Updating padding via UpdateConfig resizes splits immediately
        let mut zero_cfg = state.config.clone();
        zero_cfg.padding = PaddingConfig::ZERO;
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::UpdateConfig(Box::new(zero_cfg))),
            )
            .await;
        let snap_zero = state.build_ui_snapshot(&win_id, 100, 30);
        assert_eq!(snap_zero.splits[0].rect, Rect::new(0, 0, 100, 29));

        let mut wide_cfg = state.config.clone();
        wide_cfg.padding = PaddingConfig {
            left: 2,
            right: 2,
            bottom: 2,
            top: 0,
        };
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::UpdateConfig(Box::new(wide_cfg))),
            )
            .await;
        let snap_wide = state.build_ui_snapshot(&win_id, 100, 30);
        assert_eq!(snap_wide.splits[0].rect, Rect::new(2, 0, 96, 27));

        state.sighup_all_ptys();
    }

    #[tokio::test]
    async fn focus_last_tab_pin_all_switch_last_window_and_favorite_rename() {
        let store = Store::open_in_memory().unwrap();
        let mut state = make_test_state(store, Config::default());
        let (cid, _rx) = register_client(&mut state, 64);

        state
            .handle_client_msg(
                cid,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 100,
                    rows: 30,
                    window: None,
                    create_if_missing: true,
                },
            )
            .await;

        let main_id = state.window_order[0].clone();
        let tab1 = state.windows[&main_id].active_tab.clone();

        // Create tab2 and tab3, then FocusLastTab toggles back to tab2 -> tab3
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::NewTab {
                    title: Some("t2".into()),
                    cmd: None,
                }),
            )
            .await;
        let tab2 = state.windows[&main_id].active_tab.clone();

        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::NewTab {
                    title: Some("t3".into()),
                    cmd: None,
                }),
            )
            .await;
        let tab3 = state.windows[&main_id].active_tab.clone();
        assert_ne!(tab1, tab2);
        assert_ne!(tab2, tab3);

        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::FocusLastTab))
            .await;
        assert_eq!(state.windows[&main_id].active_tab, tab2);

        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::FocusLastTab))
            .await;
        assert_eq!(state.windows[&main_id].active_tab, tab3);

        // PinAllTabs pins all 3 tabs in main window
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::PinAllTabs))
            .await;
        assert!(state.tabs[&tab1].pinned);
        assert!(state.tabs[&tab2].pinned);
        assert!(state.tabs[&tab3].pinned);

        // Create second window "work", then SwitchLastWindow jumps back to "main" and back to "work"
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::CreateWindow {
                    name: "work".into(),
                }),
            )
            .await;
        let work_id = state.windows.values().find(|w| w.name == "work").unwrap().id.clone();
        assert_eq!(state.clients[&cid].window_id.as_ref(), Some(&work_id));

        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::SwitchLastWindow))
            .await;
        assert_eq!(state.clients[&cid].window_id.as_ref(), Some(&main_id));

        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::SwitchLastWindow))
            .await;
        assert_eq!(state.clients[&cid].window_id.as_ref(), Some(&work_id));

        // Favorite CRUD: SaveFavorite -> RenameFavorite (and reject duplicate/empty) -> DeleteFavorite
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::SaveFavorite {
                    tab_id: None,
                    name: "fav1".into(),
                }),
            )
            .await;
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::SaveFavorite {
                    tab_id: None,
                    name: "fav2".into(),
                }),
            )
            .await;
        let fav1_id = state
            .favorites
            .values()
            .find(|f| f.name == "fav1")
            .unwrap()
            .id
            .clone();

        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::RenameFavorite {
                    favorite_id: fav1_id.clone(),
                    new_name: "fav-renamed".into(),
                }),
            )
            .await;
        assert_eq!(state.favorites[&fav1_id].name, "fav-renamed");

        // Duplicate name rejected via OneShot
        let (os_cid, mut os_rx) = register_client(&mut state, 16);
        state
            .handle_client_msg(
                os_cid,
                ClientMsg::OneShot {
                    action: CommandAction::RenameFavorite {
                        favorite_id: fav1_id.clone(),
                        new_name: "fav2".into(),
                    },
                },
            )
            .await;
        assert!(matches!(
            os_rx.try_recv().unwrap(),
            ServerMsg::ActionAck { ok: false, .. }
        ));
        assert_eq!(state.favorites[&fav1_id].name, "fav-renamed");

        state.sighup_all_ptys();
    }

    #[tokio::test]
    async fn pane_join_send_break_layout_last_split_title_and_search_extract() {
        let dir =
            std::env::temp_dir().join(format!("termul-state-tmux-{}", SplitId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("state.db");
        let mut state = ServerState::new(
            Store::open_for_test(&db).unwrap(),
            Config::default(),
            tokio::sync::mpsc::channel(64).0,
        )
        .unwrap();
        let (cid, mut rx) = register_client(&mut state, 16);
        state
            .handle_client_msg(
                cid,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 100,
                    rows: 30,
                    window: None,
                    create_if_missing: true,
                },
            )
            .await;

        let win_id = state.window_order[0].clone();
        let tab1_id = state.windows[&win_id].active_tab.clone();
        let split1_id = state.tabs[&tab1_id].focused_split.clone();

        // Create tab 2 and write distinct output + scrollback + OSC 2 title
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::NewTab {
                    title: None,
                    cmd: None,
                }),
            )
            .await;
        let tab2_id = state.windows[&win_id].active_tab.clone();
        assert_ne!(tab1_id, tab2_id);
        let split2_id = state.tabs[&tab2_id].focused_split.clone();
        let pty2_id = state.live_splits[&split2_id].pty_id;
        state.handle_pty_output(
            &split2_id,
            pty2_id,
            b"\x1b]2;editor-pane\x07Visit https://termul.dev/guide\r\ncommit cafe1234\r\n",
        );

        // OSC 0/2 pane_title captured on SplitLeaf & SplitLayoutInfo; use_pane_title controls tab title
        assert_eq!(
            state.tabs[&tab2_id].root.leaf(&split2_id).unwrap().pane_title.as_deref(),
            Some("editor-pane")
        );
        let snap_default = state.build_ui_snapshot(&win_id, 100, 30);
        assert_eq!(snap_default.splits[0].pane_title.as_deref(), Some("editor-pane"));
        state.config.use_pane_title = true;
        let snap_pane_title = state.build_ui_snapshot(&win_id, 100, 30);
        assert_eq!(
            snap_pane_title
                .tabs
                .iter()
                .find(|t| t.id == tab2_id)
                .unwrap()
                .title,
            "editor-pane"
        );

        // Regex search + error + ExtractPaneItems
        while rx.try_recv().is_ok() {}
        state
            .handle_client_msg(
                cid,
                ClientMsg::SearchScrollback {
                    split_id: split2_id.clone(),
                    query: "[bad".into(),
                    mode: termul_proto::SearchMode::Regex,
                },
            )
            .await;
        match rx.try_recv().unwrap() {
            ServerMsg::SearchResults { error, matches, .. } => {
                assert!(error.is_some());
                assert!(matches.is_empty());
            }
            other => panic!("expected SearchResults error, got {other:?}"),
        }

        state
            .handle_client_msg(
                cid,
                ClientMsg::ExtractPaneItems {
                    split_id: split2_id.clone(),
                },
            )
            .await;
        match rx.try_recv().unwrap() {
            ServerMsg::ExtractedItems { items, .. } => {
                assert!(items.iter().any(|i| i.target == "https://termul.dev/guide"));
            }
            other => panic!("expected ExtractedItems, got {other:?}"),
        }

        // Persist scrollback for split2, then JoinPane split2 into tab1 (empties tab2 without deleting scrollback)
        let saved_sb = state.live_splits[&split2_id].vt.snapshot_scrollback(100);
        state
            .store
            .save_split_scrollback(&split2_id, &saved_sb)
            .unwrap();
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::FocusTab(tab1_id.clone())))
            .await;
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::JoinPane {
                    source_tab: tab2_id.clone(),
                    source_split: Some(split2_id.clone()),
                    axis: Axis::Horizontal,
                }),
            )
            .await;
        assert!(!state.tabs.contains_key(&tab2_id));
        assert_eq!(state.tabs[&tab1_id].root.leaf_count(), 2);
        assert!(state.live_splits.contains_key(&split2_id));
        // Scrollback persisted under tab1 in SQLite!
        assert!(state.store.load_split_scrollback(&split2_id).unwrap().is_some());

        // FocusLastSplit switches back and forth between split2 and split1
        assert_eq!(state.tabs[&tab1_id].focused_split, split2_id);
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::FocusDirection(termul_core::Direction::Left)),
            )
            .await;
        assert_eq!(state.tabs[&tab1_id].focused_split, split1_id);
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::FocusLastSplit))
            .await;
        assert_eq!(state.tabs[&tab1_id].focused_split, split2_id);

        // NextLayout and ApplyLayout
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::NextLayout))
            .await;
        assert_eq!(
            state.tab_layout_preset.get(&tab1_id),
            Some(&LayoutPreset::EvenHorizontal)
        );
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::ApplyLayout(LayoutPreset::Tiled)),
            )
            .await;
        assert_eq!(
            state.tab_layout_preset.get(&tab1_id),
            Some(&LayoutPreset::Tiled)
        );

        // BreakPane splits focused pane into a new tab, keeping scrollback intact
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::BreakPane))
            .await;
        let broken_tab_id = state.windows[&win_id].active_tab.clone();
        assert_ne!(broken_tab_id, tab1_id);
        assert_eq!(state.tabs[&tab1_id].root.leaf_count(), 1);
        assert_eq!(state.tabs[&broken_tab_id].root.leaf_count(), 1);
        assert_eq!(state.tabs[&broken_tab_id].focused_split, split2_id);
        assert!(state.store.load_split_scrollback(&split2_id).unwrap().is_some());

        // SendPane sends split2 back to tab1
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::SendPane {
                    target_tab: tab1_id.clone(),
                    axis: Axis::Vertical,
                }),
            )
            .await;
        assert!(!state.tabs.contains_key(&broken_tab_id));
        assert_eq!(state.tabs[&tab1_id].root.leaf_count(), 2);

        state.sighup_all_ptys();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn move_tab_to_window_moves_creates_and_handles_last_tab_and_pinned() {
        let dir = std::env::temp_dir().join(format!("termul-move-tab-{}", SplitId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("termul.db");
        let store = Store::open_for_test(&db_path).unwrap();
        let mut state = make_test_state(store, Config::default());
        let (cid, mut rx) = register_client(&mut state, 64);

        state
            .handle_client_msg(
                cid,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 100,
                    rows: 30,
                    window: Some("main".into()),
                    create_if_missing: true,
                },
            )
            .await;
        let main_win = state.window_order[0].clone();
        let tab1 = state.windows[&main_win].active_tab.clone();

        // Add second tab (tab2) in main
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::NewTab {
                    title: Some("worker".into()),
                    cmd: None,
                }),
            )
            .await;
        let tab2 = state.windows[&main_win].active_tab.clone();
        assert_ne!(tab1, tab2);

        // Create second window "ops" (switches client to ops) and add an unpinned tab there
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::CreateWindow { name: "ops".into() }),
            )
            .await;
        let ops_win = state
            .windows
            .values()
            .find(|w| w.name == "ops")
            .unwrap()
            .id
            .clone();
        let ops_tab = state.windows[&ops_win].active_tab.clone();

        // Switch client back to "main"
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::SwitchWindow("main".into())),
            )
            .await;
        assert_eq!(state.clients[&cid].window_id.as_ref(), Some(&main_win));
        assert_eq!(state.windows[&main_win].active_tab, tab2);

        // Moving active tab to its own current window is rejected cleanly
        while rx.try_recv().is_ok() {}
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::MoveTabToWindow {
                    tab_id: None,
                    target_window: "main".into(),
                    follow: false,
                }),
            )
            .await;
        assert_eq!(state.tab_window[&tab2], main_win);
        let mut saw_warn = false;
        while let Ok(msg) = rx.try_recv() {
            if matches!(msg, ServerMsg::Notification { level: NoticeLevel::Warning, .. }) {
                saw_warn = true;
            }
        }
        assert!(saw_warn, "expected warning when moving tab to its own window");

        // Pin tab2, then move tab2 -> "ops" without follow: client stays on "main", tab2 placed ahead of unpinned ops_tab
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::TogglePin(Some(tab2.clone()))),
            )
            .await;
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::MoveTabToWindow {
                    tab_id: Some(tab2.clone()),
                    target_window: "ops".into(),
                    follow: false,
                }),
            )
            .await;
        assert_eq!(state.clients[&cid].window_id.as_ref(), Some(&main_win));
        assert_eq!(state.tab_window[&tab2], ops_win);
        assert_eq!(state.windows[&main_win].tabs, vec![tab1.clone()]);
        assert_eq!(state.windows[&ops_win].tabs, vec![tab2.clone(), ops_tab.clone()]);
        assert_eq!(state.windows[&ops_win].active_tab, tab2);

        // Reopen SQLite store to verify updated window_id persisted
        let reopened = Store::open_for_test(&db_path).unwrap();
        let persisted = reopened.load_all().unwrap();
        assert!(persisted.tabs.iter().any(|(wid, t)| wid == &ops_win && t.id == tab2));

        // Move last remaining tab (tab1) in "main" to brand-new window "scratch":
        // creates "scratch" with ONLY tab1 (no extra shell tab) and auto-follows client there
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::MoveTabToWindow {
                    tab_id: None,
                    target_window: "scratch".into(),
                    follow: false,
                }),
            )
            .await;
        let scratch_win = state
            .windows
            .values()
            .find(|w| w.name == "scratch")
            .unwrap()
            .id
            .clone();
        assert_eq!(state.windows[&scratch_win].tabs, vec![tab1.clone()]);
        assert_eq!(state.windows[&scratch_win].active_tab, tab1);
        assert!(state.windows[&main_win].tabs.is_empty());
        assert_eq!(state.clients[&cid].window_id.as_ref(), Some(&scratch_win));

        state.sighup_all_ptys();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn recent_tabs_tracks_exact_mru_order_across_rapid_switches() {
        let dir = std::env::temp_dir().join(format!("termul-srv-mru-{}", SplitId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("termul.db");
        let store = Store::open_for_test(&db_path).unwrap();
        let mut state = make_test_state(store, Config::default());
        let (cid, _rx) = register_client(&mut state, 64);

        state
            .handle_client_msg(
                cid,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 80,
                    rows: 24,
                    window: Some("main".into()),
                    create_if_missing: true,
                },
            )
            .await;
        let win_id = state.window_order[0].clone();
        let tab1 = state.windows[&win_id].active_tab.clone();

        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::NewTab {
                    title: Some("t2".into()),
                    cmd: None,
                }),
            )
            .await;
        let tab2 = state.windows[&win_id].active_tab.clone();

        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::NewTab {
                    title: Some("t3".into()),
                    cmd: None,
                }),
            )
            .await;
        let tab3 = state.windows[&win_id].active_tab.clone();

        // Sub-second switch: tab3 -> tab1 -> tab2 -> tab1
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::FocusTab(tab1.clone())))
            .await;
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::FocusTab(tab2.clone())))
            .await;
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::FocusTab(tab1.clone())))
            .await;

        let snap = state.build_ui_snapshot(&win_id, 80, 24);
        assert_eq!(snap.active_tab, tab1);
        assert_eq!(snap.recent_tabs, vec![tab1.clone(), tab2.clone(), tab3.clone()]);

        state.sighup_all_ptys();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn snapshot_includes_window_tabs_and_focus_tab_switches_windows() {
        let dir = std::env::temp_dir().join(format!("termul-srv-wintabs-{}", SplitId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("termul.db");
        let store = Store::open_for_test(&db_path).unwrap();
        let mut state = make_test_state(store, Config::default());
        let (cid, _rx) = register_client(&mut state, 64);

        state
            .handle_client_msg(
                cid,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 80,
                    rows: 24,
                    window: Some("main".into()),
                    create_if_missing: true,
                },
            )
            .await;
        let main_win = state.window_order[0].clone();
        let main_tab1 = state.windows[&main_win].active_tab.clone();
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::NewTab {
                    title: Some("main-2".into()),
                    cmd: None,
                }),
            )
            .await;
        let main_tab2 = state.windows[&main_win].active_tab.clone();

        // Create second window "work" with an extra tab and archive one tab
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::CreateWindow {
                    name: "work".into(),
                }),
            )
            .await;
        let work_win = state
            .windows
            .values()
            .find(|w| w.name == "work")
            .unwrap()
            .id
            .clone();
        let work_tab1 = state.windows[&work_win].active_tab.clone();
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::NewTab {
                    title: Some("work-arch".into()),
                    cmd: None,
                }),
            )
            .await;
        let work_archived_tab = state.windows[&work_win].active_tab.clone();
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::ArchiveTab(Some(work_archived_tab.clone()))),
            )
            .await;

        let snap = state.build_ui_snapshot(&work_win, 80, 24);
        let main_summary = snap.windows.iter().find(|w| w.id == main_win).unwrap();
        let work_summary = snap.windows.iter().find(|w| w.id == work_win).unwrap();
        assert_eq!(main_summary.tabs.len(), 2);
        assert_eq!(work_summary.tabs.len(), 1);
        assert_eq!(main_summary.tabs[0].id, main_tab1);
        assert_eq!(main_summary.tabs[1].id, main_tab2);
        assert_eq!(work_summary.tabs[0].id, work_tab1);

        // Focusing main_tab1 from work switches client to main and activates main_tab1
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::FocusTab(main_tab1.clone())),
            )
            .await;
        assert_eq!(state.clients[&cid].window_id.as_ref(), Some(&main_win));
        assert_eq!(state.windows[&main_win].active_tab, main_tab1);

        // Archived tab cannot be focused via FocusTab
        let err = state
            .handle_action_inner(
                Some(cid),
                main_win.clone(),
                80,
                24,
                CommandAction::FocusTab(work_archived_tab),
                false,
            )
            .await
            .unwrap_err();
        assert!(err.contains("active window"));

        state.sighup_all_ptys();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn split_tab_index_and_smart_inspector_skip_unchanged_idle_splits() {
        let store = Store::open_in_memory().unwrap();
        let mut state = make_test_state(store, Config::default());
        let (cid, _rx) = register_client(&mut state, 64);

        state
            .handle_client_msg(
                cid,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 80,
                    rows: 10,
                    window: Some("main".into()),
                    create_if_missing: true,
                },
            )
            .await;
        let win_id = state.window_order[0].clone();
        let tab1_id = state.windows[&win_id].active_tab.clone();
        let sid1 = state.tabs[&tab1_id].focused_split.clone();

        // Populate & verify O(1) index matches tab1.
        assert_eq!(state.find_tab_by_split_cached(&sid1), Some(tab1_id.clone()));
        assert_eq!(state.split_tab.get(&sid1), Some(&tab1_id));

        // First focused inspect returns sid1; immediate second call skips it while unchanged.
        let batch1 = state.focused_split_inspect_targets();
        assert_eq!(batch1.len(), 1);
        assert_eq!(batch1[0].split_id, sid1.as_str());
        let batch2 = state.focused_split_inspect_targets();
        assert!(batch2.is_empty());

        // Marking inspect_dirty re-schedules inspection immediately.
        state.live_splits.get_mut(&sid1).unwrap().inspect_dirty = true;
        let batch3 = state.focused_split_inspect_targets();
        assert_eq!(batch3.len(), 1);

        state.sighup_all_ptys();
    }

    #[tokio::test]
    async fn global_search_finds_screen_text_across_tabs_and_sync_typing_toggles() {
        let store = Store::open_in_memory().unwrap();
        let mut state = make_test_state(store, Config::default());
        let (cid, mut client_rx) = register_client(&mut state, 64);
        state
            .handle_client_msg(
                cid,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 80,
                    rows: 20,
                    window: Some("main".into()),
                    create_if_missing: true,
                },
            )
            .await;

        let win_id = state.window_order[0].clone();
        let tab1_id = state.windows[&win_id].active_tab.clone();
        let s1 = state.tabs[&tab1_id].focused_split.clone();
        state
            .live_splits
            .get_mut(&s1)
            .unwrap()
            .vt
            .process_bytes(b"alpha SPECIAL_TOKEN one\r\n");

        // Create second tab and write another match to its visible screen
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::NewTab {
                    title: Some("logs".into()),
                    cmd: None,
                }),
            )
            .await;
        let tab2_id = state.windows[&win_id].active_tab.clone();
        let s2 = state.tabs[&tab2_id].focused_split.clone();
        state
            .live_splits
            .get_mut(&s2)
            .unwrap()
            .vt
            .process_bytes(b"beta special_token two\r\n");

        while client_rx.try_recv().is_ok() {}
        state
            .handle_client_msg(
                cid,
                ClientMsg::GlobalSearch {
                    query: "special_token".into(),
                },
            )
            .await;
        let reply = client_rx.try_recv().expect("global search reply");
        match reply {
            ServerMsg::GlobalSearchResults { query, hits } => {
                assert_eq!(query, "special_token");
                assert_eq!(hits.len(), 2);
                assert_eq!(hits[0].tab_id, tab1_id);
                assert_eq!(hits[1].tab_id, tab2_id);
                assert_eq!(hits[1].tab_title, "logs");
            }
            other => panic!("unexpected msg: {other:?}"),
        }

        // Split tab2 and test ToggleSyncTyping state + input target fan-out
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::Split(Axis::Horizontal)))
            .await;
        assert_eq!(state.tabs[&tab2_id].root.leaf_count(), 2);
        assert!(!state.build_ui_snapshot(&win_id, 80, 20).sync_typing);

        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::ToggleSyncTyping))
            .await;
        assert!(state.build_ui_snapshot(&win_id, 80, 20).sync_typing);
        let (_, targets) = state.input_target_splits(&s2);
        assert_eq!(targets.len(), 2);

        // Toggle back off
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::ToggleSyncTyping))
            .await;
        assert!(!state.build_ui_snapshot(&win_id, 80, 20).sync_typing);
        let (_, targets_off) = state.input_target_splits(&s2);
        assert_eq!(targets_off, vec![s2.clone()]);

        // Re-enable and verify cleanup on tab close
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::ToggleSyncTyping))
            .await;
        assert!(state.sync_typing_tabs.contains(&tab2_id));
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::CloseSplitOrTab { force: true }),
            )
            .await;
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::CloseSplitOrTab { force: true }),
            )
            .await;
        assert!(!state.sync_typing_tabs.contains(&tab2_id));

        state.sighup_all_ptys();
    }

    #[tokio::test]
    async fn search_visible_splits_checks_all_visible_panes_without_scrollback_or_scrolling() {
        let store = Store::open_in_memory().unwrap();
        let mut state = make_test_state(store, Config::default());
        let (cid, mut client_rx) = register_client(&mut state, 64);
        state
            .handle_client_msg(
                cid,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 80,
                    rows: 10,
                    window: Some("main".into()),
                    create_if_missing: true,
                },
            )
            .await;
        let win_id = state.window_order[0].clone();
        let tab_id = state.windows[&win_id].active_tab.clone();
        let s1 = state.tabs[&tab_id].focused_split.clone();

        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::Split(Axis::Horizontal)))
            .await;
        let s2 = state.tabs[&tab_id].focused_split.clone();
        assert_ne!(s1, s2);

        // Push scrolled-off match into s1, visible matches into both s1 and s2
        {
            let vt1 = &mut state.live_splits.get_mut(&s1).unwrap().vt;
            for i in 0..30 {
                vt1.process_bytes(format!("VIS_MATCH hist_{i:02}\r\n").as_bytes());
            }
            vt1.process_bytes(b"\x1b[2J\x1b[H");
            vt1.process_bytes(b"VIS_MATCH pane1_live\r\n");
        }
        {
            let vt2 = &mut state.live_splits.get_mut(&s2).unwrap().vt;
            vt2.process_bytes(b"VIS_MATCH pane2_live\r\n");
        }

        while client_rx.try_recv().is_ok() {}
        state
            .handle_client_msg(
                cid,
                ClientMsg::SearchVisibleSplits {
                    query: "vis_match".into(),
                    mode: termul_proto::SearchMode::Plain,
                },
            )
            .await;
        match client_rx.try_recv().expect("visible search reply") {
            ServerMsg::VisibleSplitsSearchResults {
                results, error, ..
            } => {
                assert!(error.is_none());
                assert_eq!(results.len(), 2);
                assert_eq!(results[0].0, s1);
                assert_eq!(results[0].1.len(), 1);
                assert!(results[0].1[0].preview.contains("pane1_live"));
                assert_eq!(results[1].0, s2);
                assert_eq!(results[1].1.len(), 1);
                assert!(results[1].1[0].preview.contains("pane2_live"));
            }
            other => panic!("unexpected msg: {other:?}"),
        }
        // Display offsets remain at 0 (never jumped into scrollback)
        assert_eq!(state.live_splits[&s1].vt.display_offset(), 0);
        assert_eq!(state.live_splits[&s2].vt.display_offset(), 0);

        // Zooming s2 restricts visible-split search to s2 only
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::ToggleZoom))
            .await;
        while client_rx.try_recv().is_ok() {}
        state
            .handle_client_msg(
                cid,
                ClientMsg::SearchVisibleSplits {
                    query: "vis_match".into(),
                    mode: termul_proto::SearchMode::Plain,
                },
            )
            .await;
        match client_rx.try_recv().expect("zoomed visible search reply") {
            ServerMsg::VisibleSplitsSearchResults { results, .. } => {
                assert_eq!(results.len(), 1);
                assert_eq!(results[0].0, s2);
            }
            other => panic!("unexpected msg: {other:?}"),
        }

        state.sighup_all_ptys();
    }

    #[tokio::test]
    async fn closing_or_exiting_active_tab_focuses_last_used_tab() {
        let store = Store::open_in_memory().unwrap();
        let mut state = make_test_state(store, Config::default());
        let (cid, _client_rx) = register_client(&mut state, 64);
        state
            .handle_client_msg(
                cid,
                ClientMsg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    cols: 80,
                    rows: 20,
                    window: Some("main".into()),
                    create_if_missing: true,
                },
            )
            .await;

        let win_id = state.window_order[0].clone();
        let t1 = state.windows[&win_id].active_tab.clone();
        let mut tabs = vec![t1.clone()];
        for name in ["t2", "t3", "t4"] {
            state
                .handle_client_msg(
                    cid,
                    ClientMsg::Action(CommandAction::NewTab {
                        title: Some(name.into()),
                        cmd: None,
                    }),
                )
                .await;
            tabs.push(state.windows[&win_id].active_tab.clone());
        }
        let (t2, t3, t4) = (tabs[1].clone(), tabs[2].clone(), tabs[3].clone());

        // Focus sequence: T1 -> T3 -> T2 -> T4 (MRU order: T4, T2, T3, T1)
        for tid in [&t1, &t3, &t2, &t4] {
            state
                .handle_client_msg(cid, ClientMsg::Action(CommandAction::FocusTab(tid.clone())))
                .await;
        }
        assert_eq!(state.windows[&win_id].active_tab, t4);

        // Exiting T4 (Ctrl+D / shell exit) goes to T2 (last used), not adjacent T3
        let t4_split = state.tabs[&t4].focused_split.clone();
        let t4_pty = state.live_splits[&t4_split].pty_id;
        state.handle_pty_exited(&t4_split, t4_pty).await;
        assert_eq!(state.windows[&win_id].active_tab, t2);

        // Closing T2 (prefix + x / CloseSplitOrTab) goes to T3 (next MRU)
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::CloseSplitOrTab { force: false }),
            )
            .await;
        assert_eq!(state.windows[&win_id].active_tab, t3);

        // FocusLastTab toggles to T1 (no stale previous_tab left behind)
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::FocusLastTab))
            .await;
        assert_eq!(state.windows[&win_id].active_tab, t1);

        // Archiving T1 returns to T3
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::ArchiveTab(None)))
            .await;
        assert_eq!(state.windows[&win_id].active_tab, t3);

        // Force-closing a pinned tab also returns to the last used tab
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::NewTab {
                    title: Some("t5".into()),
                    cmd: None,
                }),
            )
            .await;
        let t5 = state.windows[&win_id].active_tab.clone();
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::NewTab {
                    title: Some("t6".into()),
                    cmd: None,
                }),
            )
            .await;
        let t6 = state.windows[&win_id].active_tab.clone();
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::FocusTab(t3.clone())))
            .await;
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::FocusTab(t6.clone())))
            .await;
        state
            .handle_client_msg(cid, ClientMsg::Action(CommandAction::TogglePin(Some(t6.clone()))))
            .await;
        state
            .handle_client_msg(
                cid,
                ClientMsg::Action(CommandAction::CloseSplitOrTab { force: true }),
            )
            .await;
        assert_eq!(state.windows[&win_id].active_tab, t3);
        assert!(state.windows[&win_id].tabs.contains(&t5));

        state.sighup_all_ptys();
    }
}
