use crate::inspector::{InspectTarget, ProcessInspection};
use crate::pty::{spawn_pty, PtyHandle};
use crate::vt::VtSplit;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use termul_core::{
    compute_tab_title, load_user_ssh_config_hosts, now_unix_secs, parse_ssh_argv, BlueprintNode,
    Config, ConfigError, FavoriteBlueprint, FavoriteId, HydrateStrategy, PtyId, Rect,
    RemoveResult, SplitId, SplitLeaf, SplitNode, Tab, TabId, TabLifecycle, Window, WindowId,
};
use termul_proto::{
    ArchivedTabSummary, CommandAction, FavoriteSummary, NoticeLevel, PreviewNode, SearchHit,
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
    PtyOutput {
        split_id: SplitId,
        pty_id: PtyId,
        bytes: Vec<u8>,
    },
    PtyExited {
        split_id: SplitId,
        pty_id: PtyId,
    },
    InspectionResult {
        split_id: SplitId,
        pty_id: PtyId,
        inspection: ProcessInspection,
    },
    DamageTick,
    InspectFocusedTick,
    InspectBackgroundTick,
    AutoArchiveTick,
    CheckpointTick,
    RetentionSweepTick,
    ConfigReloaded,
    ShutdownRequested,
}

pub struct LiveSplit {
    pub vt: VtSplit,
    pub pty: Option<PtyHandle>,
    pub pty_id: PtyId,
    pub dirty: bool,
    pub force_full: bool,
    pub has_fg_process: bool,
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
    pub event_tx: mpsc::Sender<DaemonEvent>,
    pub shutdown_requested: bool,
    pub pending_archive_secs: Option<u64>,
    previous_tab: HashMap<WindowId, TabId>,
    previous_window: HashMap<u64, WindowId>,
    last_window: Option<WindowId>,
    next_pty_id: u64,
    next_client_id: u64,
}

impl ServerState {
    pub fn new(
        store: Store,
        config: Config,
        event_tx: mpsc::Sender<DaemonEvent>,
    ) -> Result<Self> {
        let ssh_hosts = if config.ssh.index_ssh_config_in_switcher {
            load_user_ssh_config_hosts()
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
            event_tx,
            shutdown_requested: false,
            pending_archive_secs: None,
            previous_tab: HashMap::new(),
            previous_window: HashMap::new(),
            last_window: None,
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
        std::env::current_dir()
            .ok()
            .filter(|p| p.is_dir())
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("/"))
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
        self.config
            .tab_bar_position
            .layout_rects(cols, rows, self.config.tab_bar_width)
            .1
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
        match spawn_pty(cwd, command, cols, rows, split_id) {
            Ok((pty, mut rx)) => {
                let tx = self.event_tx.clone();
                let sid = split_id.clone();
                tokio::spawn(async move {
                    while let Some(bytes) = rx.recv().await {
                        if tx
                            .send(DaemonEvent::PtyOutput {
                                split_id: sid.clone(),
                                pty_id,
                                bytes,
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    let _ = tx
                        .send(DaemonEvent::PtyExited {
                            split_id: sid,
                            pty_id,
                        })
                        .await;
                });

                if let Some(tab_id) = self.find_tab_by_split(split_id) {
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
                    },
                );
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
                    },
                );
            }
        }
    }

    fn write_command_to_pty(&mut self, split_id: &SplitId, cmd_parts: &[String]) {
        if cmd_parts.is_empty() {
            return;
        }
        let line = cmd_parts
            .iter()
            .map(|part| shell_quote_arg(part))
            .collect::<Vec<_>>()
            .join(" ")
            + "\n";
        if let Some(live) = self.live_splits.get(split_id) {
            if let Some(ref pty) = live.pty {
                let _ = pty.write(line.as_bytes());
            }
        }
    }

    fn find_tab_by_split(&self, split_id: &SplitId) -> Option<TabId> {
        self.tabs
            .values()
            .find(|t| t.root.contains_leaf(split_id))
            .map(|t| t.id.clone())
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

    fn record_active_tab_change(&mut self, win_id: &WindowId, new_tab: &TabId) {
        if let Some(old_tab) = self.windows.get(win_id).map(|w| w.active_tab.clone()) {
            if !old_tab.as_str().is_empty() && &old_tab != new_tab {
                self.previous_tab.insert(win_id.clone(), old_tab);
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
            })
            .collect();

        let tabs: Vec<TabSummary> = win
            .tabs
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
                    title: compute_tab_title(t, focused_leaf),
                    pinned: t.pinned,
                    is_favorite: t.favorite_id.is_some(),
                    split_count: t.root.leaf_count(),
                    is_active: t.id == win.active_tab,
                    preview: Some(preview_from_split_node(&t.root, &t.focused_split)),
                }
            })
            .collect();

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

        UiSnapshot {
            window_id: win.id.clone(),
            window_name: win.name.clone(),
            windows,
            active_tab: win.active_tab.clone(),
            tabs,
            focused_split,
            zoomed,
            splits,
            borders,
            focused_ssh,
            archive_count: archived_tabs.len(),
            archived_tabs,
            favorites,
            ssh_hosts: self.ssh_hosts.clone(),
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
                let mut cleared_reconnect_win = None;
                if !bytes.is_empty() {
                    if let Some(tab_id) = self.find_tab_by_split(&split_id) {
                        if let Some(tab) = self.tabs.get_mut(&tab_id) {
                            tab.last_focused_at = now_unix_secs();
                            if let Some(leaf) = tab.root.leaf_mut(&split_id) {
                                if leaf.pending_reconnect_cmd.take().is_some() {
                                    cleared_reconnect_win = self.tab_window.get(&tab_id).cloned();
                                }
                            }
                        }
                    }
                }
                if let Some(live) = self.live_splits.get_mut(&split_id) {
                    if !bytes.is_empty() && live.vt.exit_scrollback_mode() {
                        live.dirty = true;
                        live.force_full = true;
                    }
                    if let Some(ref pty) = live.pty {
                        let _ = pty.write(&bytes);
                    }
                }
                if let Some(wid) = cleared_reconnect_win {
                    self.broadcast_window_state(&wid).await;
                }
            }
            ClientMsg::Paste { split_id, text } => {
                let mut cleared_reconnect_win = None;
                if !text.is_empty() {
                    if let Some(tab_id) = self.find_tab_by_split(&split_id) {
                        if let Some(tab) = self.tabs.get_mut(&tab_id) {
                            tab.last_focused_at = now_unix_secs();
                            if let Some(leaf) = tab.root.leaf_mut(&split_id) {
                                if leaf.pending_reconnect_cmd.take().is_some() {
                                    cleared_reconnect_win = self.tab_window.get(&tab_id).cloned();
                                }
                            }
                        }
                    }
                }
                if let Some(live) = self.live_splits.get_mut(&split_id) {
                    if !text.is_empty() && live.vt.exit_scrollback_mode() {
                        live.dirty = true;
                        live.force_full = true;
                    }
                    let bracketed = live.vt.bracketed_paste_enabled();
                    if let Some(ref pty) = live.pty {
                        if bracketed {
                            let mut payload = Vec::with_capacity(text.len() + 12);
                            payload.extend_from_slice(b"\x1b[200~");
                            payload.extend_from_slice(text.as_bytes());
                            payload.extend_from_slice(b"\x1b[201~");
                            let _ = pty.write(&payload);
                        } else {
                            let _ = pty.write(text.as_bytes());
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
            ClientMsg::SearchScrollback { split_id, query } => {
                let matches: Vec<SearchHit> = self
                    .live_splits
                    .get(&split_id)
                    .map(|ls| ls.vt.search_scrollback(&query))
                    .unwrap_or_default();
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
                    ServerMsg::SearchResults { split_id, matches },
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
                if let Some(ls) = self.live_splits.get(&split_id) {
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
                let _ = self.store.delete_tab(&active_tab_id);

                if self.previous_tab.get(&win_id) == Some(&active_tab_id) {
                    self.previous_tab.remove(&win_id);
                }
                let mut became_empty = false;
                if let Some(win) = self.windows.get_mut(&win_id) {
                    let idx = win.tabs.iter().position(|t| t == &active_tab_id);
                    win.tabs.retain(|t| t != &active_tab_id);
                    if win.tabs.is_empty() {
                        became_empty = true;
                    } else if let Some(i) = idx {
                        let next_idx = i.min(win.tabs.len() - 1);
                        win.active_tab = win.tabs[next_idx].clone();
                    } else {
                        win.active_tab = win.tabs[0].clone();
                    }
                }
                if became_empty {
                    self.close_empty_window(&win_id).await;
                    return Ok(());
                }
                let next_active = self.windows.get(&win_id).map(|w| w.active_tab.clone());
                if let Some(tid) = next_active {
                    let area = self.content_area(cols, rows);
                    self.ensure_tab_hydrated(&tid, area);
                    self.resize_tab_splits(&tid, cols, rows);
                    self.mark_tab_full_redraw(&tid);
                }
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
            }
            CommandAction::FocusTab(tab_id) => {
                let belongs = self
                    .windows
                    .get(&win_id)
                    .is_some_and(|w| w.tabs.contains(&tab_id));
                if !belongs {
                    return Err("tab does not belong to active window".to_string());
                }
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
                    self.broadcast_window_state(&target_win).await;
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
                if let Some(tab) = self.tabs.get_mut(&active_tab_id) {
                    if tab.root.contains_leaf(&split_id) {
                        tab.focused_split = split_id;
                        tab.last_focused_at = now_unix_secs();
                    }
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
                if let Some(tab) = self.tabs.get_mut(&active_tab_id) {
                    if tab.zoomed_split.is_some() {
                        return Ok(());
                    }
                    if let Some(next_id) = tab.root.focus_direction(area, &tab.focused_split, dir) {
                        tab.focused_split = next_id;
                        tab.last_focused_at = now_unix_secs();
                    }
                }
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
            }
            CommandAction::ResizeSplit { dir, delta } => {
                let Some(active_tab_id) = self.windows.get(&win_id).map(|w| w.active_tab.clone())
                else {
                    return Ok(());
                };
                if let Some(tab) = self.tabs.get_mut(&active_tab_id) {
                    let target = tab.focused_split.clone();
                    tab.root.resize_leaf(&target, dir, delta);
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
                    tab.root.set_branch_ratio(&path, ratio);
                }
                self.resize_tab_splits(&active_tab_id, cols, rows);
                self.mark_tab_full_redraw(&active_tab_id);
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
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
                            .max_by_key(|tid| self.tabs.get(*tid).map_or(0, |t| t.last_focused_at))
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

                if let Some(win) = self.windows.get_mut(&target_win) {
                    if !win.tabs.contains(&tid) {
                        win.tabs.push(tid.clone());
                    }
                    if !win.active_tab.as_str().is_empty() && win.active_tab != tid {
                        self.previous_tab.insert(target_win.clone(), win.active_tab.clone());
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
                let tab_bar_changed = self.config.tab_bar_position != new_config.tab_bar_position
                    || self.config.tab_bar_width != new_config.tab_bar_width;
                let ssh_cfg_changed = self.config.ssh.index_ssh_config_in_switcher
                    != new_config.ssh.index_ssh_config_in_switcher;
                self.config = new_config;
                self.pending_archive_secs =
                    Some(self.config.archive.idle_timeout_secs().clamp(1, 60));
                if ssh_cfg_changed {
                    self.ssh_hosts = if self.config.ssh.index_ssh_config_in_switcher {
                        load_user_ssh_config_hosts()
                    } else {
                        Vec::new()
                    };
                }
                let path = termul_core::config_path();
                if let Err(err) = self.config.save_to_path(&path) {
                    let msg = format!("Saved in memory; failed writing {}: {err}", path.display());
                    if let Some(cid) = client_id.filter(|_| !is_oneshot) {
                        self.notify_client(cid, NoticeLevel::Warning, &msg).await;
                    }
                }
                if tab_bar_changed {
                    self.apply_tab_bar_layout_change().await;
                }
                self.broadcast_config_updated();
                self.broadcast_all_windows().await;
            }
            CommandAction::OpenConfigFile => {
                let path = termul_core::config_path();
                if !path.exists() {
                    if let Err(err) = self.config.save_to_path(&path) {
                        return Err(format!("failed to create {}: {err}", path.display()));
                    }
                }
                let editor = std::env::var("VISUAL")
                    .or_else(|_| std::env::var("EDITOR"))
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "vi".to_string());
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

    pub fn handle_pty_output(&mut self, split_id: &SplitId, pty_id: PtyId, bytes: &[u8]) {
        let Some(ls) = self.live_splits.get_mut(split_id) else {
            return;
        };
        if ls.pty_id != pty_id {
            return;
        }
        let events = ls.vt.process_bytes(bytes);
        let osc7_cwd = events.osc7_cwd;
        let clipboard_text = events.clipboard_text;
        let mouse_mode_changed = events.mouse_mode_changed;
        if events.dirty {
            ls.dirty = true;
        }
        if !events.pty_replies.is_empty() {
            if let Some(ref pty) = ls.pty {
                for reply in events.pty_replies {
                    let _ = pty.write(&reply);
                }
            }
        }

        let now = now_unix_secs();
        let mut persist_window: Option<WindowId> = None;
        let mut notify_window: Option<WindowId> = None;
        let mut owner_tab_and_win: Option<(TabId, WindowId)> = None;

        if let Some(tab_id) = self.find_tab_by_split(split_id) {
            let wid = self.tab_window.get(&tab_id).cloned();
            if let Some(ref w) = wid {
                owner_tab_and_win = Some((tab_id.clone(), w.clone()));
            }
            if let Some(tab) = self.tabs.get_mut(&tab_id) {
                tab.last_output_at = now;
                // Do not let remote SSH shells overwrite local split CWD via OSC 7.
                if let Some(new_cwd) = osc7_cwd {
                    if let Some(leaf) = tab.root.leaf_mut(split_id) {
                        if leaf.ssh.is_none() && leaf.cwd != new_cwd {
                            leaf.cwd = new_cwd;
                            persist_window = wid.clone();
                            notify_window = wid.clone();
                        }
                    }
                }
            }
            if mouse_mode_changed && notify_window.is_none() {
                notify_window = wid;
            }
        }

        if let Some(wid) = persist_window {
            self.persist_window_and_tabs(&wid);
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
            return;
        };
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
        if self.previous_tab.get(&win_id) == Some(&tab_id) {
            self.previous_tab.remove(&win_id);
        }
        self.tabs.remove(&tab_id);
        self.tab_window.remove(&tab_id);
        let _ = self.store.delete_tab(&tab_id);

        let mut became_empty = false;
        let mut active_changed = false;
        if let Some(win) = self.windows.get_mut(&win_id) {
            win.tabs.retain(|t| t != &tab_id);
            if win.active_tab == tab_id {
                if win.tabs.is_empty() {
                    if was_archived {
                        win.active_tab = TabId::from("");
                        active_changed = true;
                    } else {
                        became_empty = true;
                    }
                } else {
                    active_changed = true;
                    win.active_tab = win.tabs[0].clone();
                }
            }
        }
        if became_empty {
            self.close_empty_window(&win_id).await;
            return;
        }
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
    ) {
        // Ignore stale inspection results from closed/cold-archived/replaced PTYs.
        let Some(ls) = self.live_splits.get_mut(split_id) else {
            return;
        };
        if ls.pty_id != pty_id || ls.pty.is_none() {
            return;
        }
        ls.has_fg_process = !inspection.is_idle || inspection.ssh.is_some();

        let Some(tab_id) = self.find_tab_by_split(split_id) else {
            return;
        };
        let Some(win_id) = self.tab_window.get(&tab_id).cloned() else {
            return;
        };
        let Some(tab) = self.tabs.get_mut(&tab_id) else {
            return;
        };
        if matches!(tab.lifecycle, TabLifecycle::ColdArchived { .. }) {
            return;
        }
        let is_archived = tab.is_archived();
        let Some(leaf) = tab.root.leaf_mut(split_id) else {
            return;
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
                self.persist_window_and_tabs(&win_id);
                self.broadcast_window_state(&win_id).await;
            }
        }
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
        let mut split_msgs: HashMap<SplitId, ServerMsg> = HashMap::new();
        for sid in all_visible {
            if let Some(ls) = self.live_splits.get_mut(&sid) {
                let need_full = ls.force_full || force_full_splits.contains(&sid);
                if !ls.dirty && !need_full {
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

        let mut dead_clients = Vec::new();
        for (cid, visible_splits, had_full_sync) in client_visible {
            let mut hit_full = false;
            let mut closed = false;
            if let Some(client) = self.clients.get(&cid) {
                for sid in &visible_splits {
                    if let Some(msg) = split_msgs.get(sid) {
                        match client.tx.try_send(msg.clone()) {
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
        if self.previous_tab.get(&win_id) == Some(tid) {
            self.previous_tab.remove(&win_id);
        }

        let any_busy = self.tab_has_live_busy_split(&tab);

        if let Some(win) = self.windows.get_mut(&win_id) {
            let old_idx = win.tabs.iter().position(|t| t == tid);
            win.tabs.retain(|t| t != tid);
            if win.active_tab == *tid {
                if win.tabs.is_empty() {
                    win.active_tab = TabId::from("");
                } else if let Some(i) = old_idx {
                    let next_i = i.min(win.tabs.len() - 1);
                    win.active_tab = win.tabs[next_i].clone();
                } else {
                    win.active_tab = win.tabs[0].clone();
                }
            }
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
        for leaf in tab_clone.root.leaves() {
            if let Some(ls) = self.live_splits.remove(&leaf.id) {
                if !ls.vt.in_alt_screen() {
                    let snap = ls.vt.snapshot_scrollback(max_lines);
                    let _ = self.store.save_split_scrollback(&leaf.id, &snap);
                }
                if let Some(pty) = ls.pty {
                    pty.send_sighup();
                }
            }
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

    pub fn checkpoint_all_scrollbacks(&mut self) {
        let max_lines = self.config.archive.scrollback_lines;
        let window_ids: Vec<WindowId> = self.window_order.clone();
        for wid in window_ids {
            self.persist_window_and_tabs(&wid);
        }
        for (sid, ls) in &self.live_splits {
            if ls.vt.in_alt_screen() {
                continue;
            }
            let snap = ls.vt.snapshot_scrollback(max_lines);
            if let Err(err) = self.store.save_split_scrollback(sid, &snap) {
                warn!(split = %sid, "failed to checkpoint scrollback: {err}");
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
        let path = termul_core::config_path();
        let new_config = match Config::load_checked(&path) {
            Ok(cfg) => cfg,
            Err(ConfigError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                Config::default()
            }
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

        let tab_bar_changed = self.config.tab_bar_position != new_config.tab_bar_position
            || self.config.tab_bar_width != new_config.tab_bar_width;
        self.config = new_config;
        self.pending_archive_secs = Some(self.config.archive.idle_timeout_secs().clamp(1, 60));
        self.ssh_hosts = if self.config.ssh.index_ssh_config_in_switcher {
            load_user_ssh_config_hosts()
        } else {
            Vec::new()
        };

        if tab_bar_changed {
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

    pub fn focused_split_inspect_targets(&self) -> Vec<InspectTarget> {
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
        focused_ids
            .into_iter()
            .filter_map(|sid| {
                let ls = self.live_splits.get(&sid)?;
                let pty = ls.pty.as_ref()?;
                Some((
                    sid,
                    ls.pty_id,
                    pty.master_fd_clone(),
                    pty.child_pid,
                    pty.shell_pgid,
                ))
            })
            .collect()
    }

    pub fn background_split_inspect_targets(&self) -> Vec<InspectTarget> {
        let focused: HashSet<SplitId> = self
            .focused_split_inspect_targets()
            .into_iter()
            .map(|(sid, _, _, _, _)| sid)
            .collect();
        self.live_splits
            .iter()
            .filter(|(sid, _)| !focused.contains(*sid))
            .filter_map(|(sid, ls)| {
                let pty = ls.pty.as_ref()?;
                Some((
                    sid.clone(),
                    ls.pty_id,
                    pty.master_fd_clone(),
                    pty.child_pid,
                    pty.shell_pgid,
                ))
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

fn shell_quote_arg(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b'@' | b':'))
    {
        arg.to_string()
    } else {
        let escaped = arg.replace('\'', "'\"'\"'");
        format!("'{escaped}'")
    }
}

fn shorten_home_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            if raw == home {
                return "~".to_string();
            }
            if let Some(rest) = raw.strip_prefix(&home) {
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
            let store = Store::open(&db).unwrap();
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
        let store2 = Store::open(&db).unwrap();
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
        use termul_core::TabBarPosition;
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
        assert_eq!(snap_bottom.splits[0].rect, Rect::new(0, 0, 100, 29));

        for (pos, expected_rect) in [
            (TabBarPosition::Top, Rect::new(0, 1, 100, 29)),
            (TabBarPosition::Left, Rect::new(24, 0, 76, 30)),
            (TabBarPosition::Right, Rect::new(0, 0, 76, 30)),
            (TabBarPosition::Bottom, Rect::new(0, 0, 100, 29)),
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
}
