use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use termul_core::{
    now_unix_secs, Axis, Config, Direction, PaddingConfig, SplitId, SplitLeaf, SplitNode, Tab,
    TabId, TabLifecycle,
};
use termul_proto::framing::{read_frame, write_frame};
use termul_proto::{
    ClientMsg, CommandAction, DirtyCell, ExtractedItem, MouseMode, ScrollbackAction,
    ScrollbackSelectionKind, SearchMode, SearchPreset, ServerMsg, UiSnapshot, FLAG_SELECTED,
    PROTOCOL_VERSION,
};
use termul_store::Store;
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use uuid::Uuid;

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_termul")
}

/// Create a fresh temp directory for the daemon harness.
///
/// On platforms where `$TMPDIR` is a long per-user path (notably macOS
/// `/var/folders/.../T/`), appending `termul-e2e-<uuid>` can push the Unix socket
/// path (`<dir>/termul.sock`) past the platform's `sun_path` limit, so `bind`
/// fails with "path must be shorter than SUN_LEN". Fall back to a short `/tmp`
/// base in that case so the suite is bindable on both macOS and Linux.
fn harness_temp_dir() -> PathBuf {
    let candidate = std::env::temp_dir().join(format!("termul-e2e-{}", Uuid::new_v4()));
    if ccore::paths::socket_path_within_limit(&candidate.join("termul.sock")) {
        candidate
    } else {
        PathBuf::from("/tmp").join(format!("termul-e2e-{}", Uuid::new_v4()))
    }
}

struct DaemonHarness {
    dir: PathBuf,
    sock: PathBuf,
    db: PathBuf,
    cfg: PathBuf,
    child: Option<Child>,
}

impl DaemonHarness {
    fn new(config_toml: Option<&str>) -> Self {
        let dir = harness_temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("termul.sock");
        let db = dir.join("state.db");
        let cfg = dir.join("config.toml");
        if let Some(toml) = config_toml {
            std::fs::write(&cfg, toml).unwrap();
        }
        let mut h = Self {
            dir,
            sock,
            db,
            cfg,
            child: None,
        };
        h.start_daemon();
        h
    }

    fn start_daemon(&mut self) {
        // Capture the daemon's output so startup failures (socket path over the
        // sun_path limit, SQLite errors, lock contention, …) surface as the real
        // error instead of an opaque "socket did not come up" timeout.
        let log_path = self.dir.join("daemon.log");
        let log = std::fs::File::create(&log_path).expect("create daemon log");
        let log_out = log.try_clone().expect("clone daemon log for stdout");
        let log_err = log.try_clone().expect("clone daemon log for stderr");
        let child = Command::new(bin_path())
            .arg("daemon")
            .env("TERMUL_SOCKET", &self.sock)
            .env("TERMUL_DB", &self.db)
            .env("TERMUL_CONFIG", &self.cfg)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_out))
            .stderr(Stdio::from(log_err))
            .spawn()
            .expect("spawn daemon");
        self.child = Some(child);

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if std::os::unix::net::UnixStream::connect(&self.sock).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let status = self.child.as_mut().unwrap().try_wait().ok().flatten();
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        panic!(
            "daemon socket did not come up at {} (exit={status:?})\n--- daemon output ---\n{log}",
            self.sock.display()
        );
    }

    fn stop_daemon_wait(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.wait();
        }
    }

    async fn connect(&self, cols: u16, rows: u16) -> TestClient {
        let stream = UnixStream::connect(&self.sock).await.unwrap();
        let (mut reader, mut writer) = stream.into_split();
        write_frame(
            &mut writer,
            &ClientMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
                cols,
                rows,
                window: None,
                create_if_missing: true,
            },
        )
        .await
        .unwrap();

        let (tx, rx) = mpsc::channel(512);
        let reader_task = tokio::spawn(async move {
            while let Ok(Some(msg)) = read_frame::<_, ServerMsg>(&mut reader).await {
                if tx.send(msg).await.is_err() {
                    break;
                }
            }
        });

        let mut client = TestClient {
            rx,
            reader_task,
            writer,
            snapshot: None,
            grids: HashMap::new(),
            display_offsets: HashMap::new(),
            history_sizes: HashMap::new(),
            selected_cells: HashMap::new(),
            clipboard_texts: Vec::new(),
            notifications: Vec::new(),
            search_results: None,
            global_search_results: None,
            visible_search_results: None,
            search_error: None,
            extracted_items: None,
            config_updates: Vec::new(),
        };
        client
            .wait_until(Duration::from_secs(3), |c| c.snapshot.is_some())
            .await;
        client
    }
}

impl Drop for DaemonHarness {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn id(&self) -> u32 {
        self.0.as_ref().expect("child still owned").id()
    }

    fn wait(mut self) -> std::io::Result<std::process::ExitStatus> {
        self.0.take().expect("child still owned").wait()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

type VisibleSearchResults = (String, Vec<(SplitId, Vec<termul_proto::SearchHit>)>);

struct TestClient {
    rx: mpsc::Receiver<ServerMsg>,
    reader_task: tokio::task::JoinHandle<()>,
    writer: OwnedWriteHalf,
    snapshot: Option<UiSnapshot>,
    grids: HashMap<SplitId, Vec<Vec<char>>>,
    display_offsets: HashMap<SplitId, u32>,
    history_sizes: HashMap<SplitId, u32>,
    selected_cells: HashMap<SplitId, Vec<(u16, u16)>>,
    clipboard_texts: Vec<String>,
    notifications: Vec<String>,
    search_results: Option<Vec<termul_proto::SearchHit>>,
    global_search_results: Option<(String, Vec<termul_proto::GlobalSearchHit>)>,
    visible_search_results: Option<VisibleSearchResults>,
    search_error: Option<String>,
    extracted_items: Option<Vec<ExtractedItem>>,
    config_updates: Vec<termul_core::Config>,
}

impl Drop for TestClient {
    fn drop(&mut self) {
        self.reader_task.abort();
    }
}

impl TestClient {
    async fn send(&mut self, msg: ClientMsg) {
        write_frame(&mut self.writer, &msg).await.unwrap();
    }

    async fn pump_once(&mut self, timeout: Duration) -> Option<ServerMsg> {
        let Ok(Some(msg)) = tokio::time::timeout(timeout, self.rx.recv()).await else {
            return None;
        };
        match &msg {
            ServerMsg::Welcome { state, .. } | ServerMsg::StateDelta(state) => {
                self.snapshot = Some((**state).clone());
            }
            ServerMsg::GridDamage {
                split_id,
                dirty_cells,
                display_offset,
                history_size,
                clear_first,
                ..
            } => {
                self.display_offsets.insert(split_id.clone(), *display_offset);
                self.history_sizes.insert(split_id.clone(), *history_size);
                if *clear_first {
                    let sel = dirty_cells
                        .iter()
                        .filter(|c| (c.flags & FLAG_SELECTED) != 0)
                        .map(|c| (c.col, c.row))
                        .collect();
                    self.selected_cells.insert(split_id.clone(), sel);
                }
                self.apply_damage(split_id, dirty_cells, *clear_first);
            }
            ServerMsg::ClipboardText { text } => {
                self.clipboard_texts.push(text.clone());
            }
            ServerMsg::Notification { text, .. } => {
                self.notifications.push(text.clone());
            }
            ServerMsg::SearchResults { matches, error, .. } => {
                self.search_results = Some(matches.clone());
                self.search_error = error.clone();
            }
            ServerMsg::GlobalSearchResults { query, hits } => {
                self.global_search_results = Some((query.clone(), hits.clone()));
            }
            ServerMsg::VisibleSplitsSearchResults { query, results, .. } => {
                self.visible_search_results = Some((query.clone(), results.clone()));
            }
            ServerMsg::ExtractedItems { items, .. } => {
                self.extracted_items = Some(items.clone());
            }
            ServerMsg::ConfigUpdated { config, .. } => {
                self.config_updates.push((**config).clone());
            }
            _ => {}
        }
        Some(msg)
    }

    fn apply_damage(&mut self, split_id: &SplitId, cells: &[DirtyCell], clear_first: bool) {
        let grid = self
            .grids
            .entry(split_id.clone())
            .or_insert_with(|| vec![vec![' '; 200]; 80]);
        if clear_first {
            for row in grid.iter_mut() {
                row.fill(' ');
            }
        }
        for c in cells {
            if (c.row as usize) < grid.len() && (c.col as usize) < grid[0].len() {
                grid[c.row as usize][c.col as usize] = c.ch;
            }
        }
    }

    fn split_text(&self, split_id: &SplitId) -> String {
        let Some(grid) = self.grids.get(split_id) else {
            return String::new();
        };
        grid.iter()
            .map(|r| r.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn wait_until(&mut self, max_wait: Duration, pred: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + max_wait;
        while !pred(self) {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                let mut dump = String::new();
                for (sid, grid) in &self.grids {
                    dump.push_str(&format!("[split {sid}]\n"));
                    for row in grid {
                        let line: String = row.iter().collect();
                        let trimmed = line.trim_end();
                        if !trimmed.is_empty() {
                            dump.push_str(trimmed);
                            dump.push('\n');
                        }
                    }
                }
                panic!(
                    "condition timed out after {max_wait:?}\n--- screen content at timeout ---\n{dump}"
                );
            }
            let _ = self.pump_once(rem.min(Duration::from_millis(50))).await;
        }
    }
}

#[tokio::test]
async fn m1_core_pty_resize_detach_reattach() {
    let h = DaemonHarness::new(None);
    let mut c1 = h.connect(100, 30).await;
    let sid = c1.snapshot.as_ref().unwrap().focused_split.clone();

    c1.send(ClientMsg::InputBytes {
        split_id: sid.clone(),
        bytes: b"echo TERMUL_E2E_M1\n".to_vec(),
    })
    .await;
    c1.wait_until(Duration::from_secs(3), |c| {
        c.split_text(&sid).contains("TERMUL_E2E_M1")
    })
    .await;

    // Resize
    c1.send(ClientMsg::Resize {
        cols: 120,
        rows: 40,
    })
    .await;
    c1.wait_until(Duration::from_secs(2), |c| {
        c.snapshot
            .as_ref()
            .is_some_and(|s| s.splits[0].rect.width == 118 && s.splits[0].rect.height == 38)
    })
    .await;

    // Detach
    c1.send(ClientMsg::Detach).await;
    drop(c1);

    // Reattach
    let mut c2 = h.connect(120, 40).await;
    let sid2 = c2.snapshot.as_ref().unwrap().focused_split.clone();
    assert_eq!(sid, sid2);
    c2.send(ClientMsg::InputBytes {
        split_id: sid2.clone(),
        bytes: b"echo TERMUL_STILL_ALIVE\n".to_vec(),
    })
    .await;
    c2.wait_until(Duration::from_secs(3), |c| {
        c.split_text(&sid2).contains("TERMUL_STILL_ALIVE")
    })
    .await;
}

fn build_mock_ssh(bin_dir: &Path) {
    std::fs::create_dir_all(bin_dir).unwrap();
    let src = bin_dir.join("mock_ssh.c");
    let exe = bin_dir.join("ssh");
    std::fs::write(&src, "#include <unistd.h>\nint main(void) { sleep(15); return 0; }\n").unwrap();
    let status = Command::new("cc")
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .status()
        .expect("compile mock ssh");
    assert!(status.success(), "cc mock_ssh failed");
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[tokio::test]
async fn m2_splits_osc7_naming_and_live_ssh_proc_inspector() {
    let h = DaemonHarness::new(None);
    let bin_dir = h.dir.join("bin");
    build_mock_ssh(&bin_dir);

    let mut c = h.connect(101, 41).await;

    // Create 3 splits via BSP horizontal + vertical
    c.send(ClientMsg::Action(CommandAction::Split(Axis::Horizontal)))
        .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.splits.len() == 2)
    })
    .await;

    c.send(ClientMsg::Action(CommandAction::Split(Axis::Vertical)))
        .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.splits.len() == 3)
    })
    .await;

    // Focus direction up and zoom/unzoom
    let split_bottom = c.snapshot.as_ref().unwrap().focused_split.clone();
    c.send(ClientMsg::Action(CommandAction::FocusDirection(
        Direction::Up,
    )))
    .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.focused_split != split_bottom)
    })
    .await;

    c.send(ClientMsg::Action(CommandAction::ToggleZoom)).await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.zoomed && s.splits.len() == 1)
    })
    .await;

    c.send(ClientMsg::Action(CommandAction::ToggleZoom)).await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| !s.zoomed && s.splits.len() == 3)
    })
    .await;

    // Emit OSC 7 CWD update
    let sid = c.snapshot.as_ref().unwrap().focused_split.clone();
    c.send(ClientMsg::InputBytes {
        split_id: sid.clone(),
        bytes: b"printf '\\033]7;file://localhost/tmp\\007'\n".to_vec(),
    })
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| {
            s.splits
                .iter()
                .find(|sp| sp.id == sid)
                .is_some_and(|sp| sp.cwd == "/tmp")
        })
    })
    .await;

    // Run mock `ssh -p 2222 -l deploy prod-db` and verify live /proc inspection detects it
    let cmd = format!(
        "PATH=\"{}:$PATH\" ssh -p 2222 -l deploy prod-db\n",
        bin_dir.display()
    );
    c.send(ClientMsg::InputBytes {
        split_id: sid.clone(),
        bytes: cmd.into_bytes(),
    })
    .await;

    c.wait_until(Duration::from_secs(4), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| {
            s.focused_ssh
                .as_ref()
                .is_some_and(|ssh| ssh.alias == "prod-db" && ssh.user.as_deref() == Some("deploy"))
        })
    })
    .await;

    let snap = c.snapshot.as_ref().unwrap();
    assert_eq!(
        snap.tabs.iter().find(|t| t.is_active).unwrap().title,
        "prod-db"
    );
}

#[tokio::test]
async fn m3_scrollback_search_and_setup_keys() {
    let h = DaemonHarness::new(None);
    let mut c = h.connect(80, 12).await;
    let sid = c.snapshot.as_ref().unwrap().focused_split.clone();

    c.send(ClientMsg::InputBytes {
        split_id: sid.clone(),
        bytes: b"i=1; while [ $i -le 80 ]; do echo \"ROW_${i}_MARKER\"; i=$((i+1)); done\n".to_vec(),
    })
    .await;
    c.wait_until(Duration::from_secs(4), |cl| {
        cl.split_text(&sid).contains("ROW_80_MARKER")
    })
    .await;

    c.send(ClientMsg::SearchScrollback {
        split_id: sid.clone(),
        query: "ROW_15_MARKER".to_string(),
        mode: SearchMode::Plain,
    })
    .await;
    c.wait_until(Duration::from_secs(2), |cl| cl.search_results.is_some())
        .await;

    let hits = c.search_results.as_ref().unwrap();
    assert!(!hits.is_empty());
    assert!(hits.iter().any(|h| h.line_offset < 0));

    // Verify setup-keys CLI for all 5 terminals
    for term in ["ghostty", "kitty", "wezterm", "alacritty", "iterm2"] {
        let out = Command::new(bin_path())
            .args(["setup-keys", term])
            .output()
            .unwrap();
        assert!(out.status.success(), "setup-keys {term} failed");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("[112;9u"));
    }

    // Verify setup-keys --apply creates missing alacritty.toml cleanly
    let xdg_dir = h.dir.join("xdg_cfg");
    let apply_out = Command::new(bin_path())
        .args(["setup-keys", "alacritty", "--apply"])
        .env("HOME", &h.dir)
        .env("XDG_CONFIG_HOME", &xdg_dir)
        .output()
        .unwrap();
    assert!(
        apply_out.status.success(),
        "setup-keys alacritty --apply failed: {}",
        String::from_utf8_lossy(&apply_out.stderr)
    );
    let alacritty_cfg = xdg_dir.join("alacritty").join("alacritty.toml");
    assert!(alacritty_cfg.exists(), "alacritty.toml should be created");
    let raw = std::fs::read_to_string(&alacritty_cfg).unwrap();
    assert!(raw.contains("[112;9u") && raw.contains(r"\u001b"));
}

#[tokio::test]
async fn m4_pin_favorite_and_two_tier_auto_archive() {
    let cfg = r#"
[archive]
enabled = true
idle_timeout = "1s"
retention = "14d"
"#;
    let h = DaemonHarness::new(Some(cfg));
    let mut c = h.connect(80, 24).await;

    // Tab 1: pin it and verify close guard refuses force=false
    let t1 = c.snapshot.as_ref().unwrap().active_tab.clone();
    c.send(ClientMsg::Action(CommandAction::TogglePin(Some(t1.clone()))))
        .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.tabs.iter().any(|t| t.id == t1 && t.pinned))
    })
    .await;

    c.send(ClientMsg::Action(CommandAction::CloseSplitOrTab {
        force: false,
    }))
    .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.notifications.iter().any(|n| n.contains("pinned"))
    })
    .await;
    assert!(c.snapshot.as_ref().unwrap().tabs.iter().any(|t| t.id == t1));

    // Tab 2: create 2 splits, save as favorite, spawn favorite
    c.send(ClientMsg::Action(CommandAction::NewTab {
        title: Some("blueprint-src".into()),
        cmd: None,
    }))
    .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.tabs.len() == 2)
    })
    .await;

    c.send(ClientMsg::Action(CommandAction::Split(Axis::Horizontal)))
        .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.splits.len() == 2)
    })
    .await;

    c.send(ClientMsg::Action(CommandAction::SaveFavorite {
        tab_id: None,
        name: "dev-pair".into(),
    }))
    .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.favorites.iter().any(|f| f.name == "dev-pair" && f.split_count == 2))
    })
    .await;

    let fav_id = c.snapshot.as_ref().unwrap().favorites[0].id.clone();
    c.send(ClientMsg::Action(CommandAction::SpawnFavorite(fav_id)))
        .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.tabs.len() == 3 && s.splits.len() == 2)
    })
    .await;

    // Tab 4: busy tab running `sleep 20` -> should Warm Archive!
    c.send(ClientMsg::Action(CommandAction::NewTab {
        title: Some("busy-job".into()),
        cmd: None,
    }))
    .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.tabs.len() == 4 && s.tabs.iter().any(|t| t.title == "busy-job"))
    })
    .await;
    let busy_tab_id = c.snapshot.as_ref().unwrap().active_tab.clone();
    let busy_split_id = c.snapshot.as_ref().unwrap().focused_split.clone();
    c.send(ClientMsg::InputBytes {
        split_id: busy_split_id,
        bytes: b"sleep 20\n".to_vec(),
    })
    .await;

    // Wait for inspector to notice `sleep` and for 1s auto-archive sweep to archive unpinned idle tabs.
    c.wait_until(Duration::from_secs(6), |cl| {
        let Some(s) = cl.snapshot.as_ref() else {
            return false;
        };
        let pinned_stayed = s.tabs.iter().any(|t| t.id == t1 && t.pinned);
        let warm_present = s
            .archived_tabs
            .iter()
            .any(|a| a.id == busy_tab_id && a.warm);
        let cold_present = s.archived_tabs.iter().any(|a| !a.warm);
        pinned_stayed && warm_present && cold_present
    })
    .await;

    // Restore both a Cold tab and the Warm tab
    let cold_id = c
        .snapshot
        .as_ref()
        .unwrap()
        .archived_tabs
        .iter()
        .find(|a| !a.warm)
        .unwrap()
        .id
        .clone();

    c.send(ClientMsg::Action(CommandAction::RestoreTab(cold_id.clone())))
        .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.tabs.iter().any(|t| t.id == cold_id))
    })
    .await;

    c.send(ClientMsg::Action(CommandAction::RestoreTab(
        busy_tab_id.clone(),
    )))
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.tabs.iter().any(|t| t.id == busy_tab_id))
    })
    .await;
}

#[tokio::test]
async fn m5_reboot_survival_ssh_reconnect_ttl_and_hot_reload() {
    let mut h = DaemonHarness::new(Some(
        r#"
theme = "tokyo-night"
[archive]
enabled = true
idle_timeout = "2h"
retention = "14d"
"#,
    ));

    let bin_dir = h.dir.join("bin");
    build_mock_ssh(&bin_dir);

    let mut c = h.connect(80, 24).await;
    let sid1 = c.snapshot.as_ref().unwrap().focused_split.clone();
    c.send(ClientMsg::InputBytes {
        split_id: sid1.clone(),
        bytes: b"echo REBOOT_SURVIVE_XYZ\n".to_vec(),
    })
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.split_text(&sid1).contains("REBOOT_SURVIVE_XYZ")
    })
    .await;

    // Tab 2 running mock ssh
    c.send(ClientMsg::Action(CommandAction::NewTab {
        title: None,
        cmd: None,
    }))
    .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.tabs.len() == 2)
    })
    .await;
    let t2_id = c.snapshot.as_ref().unwrap().active_tab.clone();
    let sid2 = c.snapshot.as_ref().unwrap().focused_split.clone();
    let ssh_cmd = format!("PATH=\"{}:$PATH\" ssh prod-db\n", bin_dir.display());
    c.send(ClientMsg::InputBytes {
        split_id: sid2.clone(),
        bytes: ssh_cmd.into_bytes(),
    })
    .await;
    c.wait_until(Duration::from_secs(4), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.focused_ssh.as_ref().is_some_and(|x| x.alias == "prod-db"))
    })
    .await;

    // Shutdown cleanly
    c.send(ClientMsg::Shutdown).await;
    drop(c);
    h.stop_daemon_wait();

    // Seed an expired ColdArchived tab + a pinned ColdArchived tab (20d old) in SQLite before reboot
    {
        let mut store = Store::open_for_test(&h.db).unwrap();
        let state = store.load_all().unwrap();
        let win_id = state.windows[0].id.clone();
        let old_ts = now_unix_secs() - 20 * 86400;

        let expired_tab = Tab {
            id: TabId::from("expired_cold"),
            title_override: Some("old-temp".into()),
            pinned: false,
            favorite_id: None,
            lifecycle: TabLifecycle::ColdArchived {
                archived_at: old_ts,
            },
            root: SplitNode::Leaf(SplitLeaf::new(
                SplitId::from("expired_split"),
                PathBuf::from("/tmp"),
            )),
            focused_split: SplitId::from("expired_split"),
            zoomed_split: None,
            last_focused_at: old_ts,
            last_output_at: old_ts,
        };
        store
            .upsert_tab_and_splits(&win_id, &expired_tab, 10)
            .unwrap();

        let pinned_old = Tab {
            id: TabId::from("pinned_old_cold"),
            title_override: Some("keep-pinned".into()),
            pinned: true,
            favorite_id: None,
            lifecycle: TabLifecycle::ColdArchived {
                archived_at: old_ts,
            },
            root: SplitNode::Leaf(SplitLeaf::new(
                SplitId::from("pinned_old_split"),
                PathBuf::from("/tmp"),
            )),
            focused_split: SplitId::from("pinned_old_split"),
            zoomed_split: None,
            last_focused_at: old_ts,
            last_output_at: old_ts,
        };
        store
            .upsert_tab_and_splits(&win_id, &pinned_old, 11)
            .unwrap();
    }

    // Restart daemon (simulating post-reboot)
    h.start_daemon();
    let mut c2 = h.connect(80, 24).await;

    // Verify TTL sweep deleted `expired_cold` but preserved `pinned_old_cold`
    let snap = c2.snapshot.as_ref().unwrap();
    assert!(!snap.archived_tabs.iter().any(|a| a.id.as_str() == "expired_cold"));
    assert!(snap
        .archived_tabs
        .iter()
        .any(|a| a.id.as_str() == "pinned_old_cold"));

    // Verify SSH tab has pending_reconnect_cmd instead of auto-executing ssh!
    assert_eq!(snap.active_tab, t2_id);
    let ssh_split_info = snap.splits.iter().find(|s| s.id == sid2).unwrap();
    assert!(ssh_split_info.pending_reconnect_cmd.is_some());

    // Focus Tab 1 and verify scrollback was hydrated from SQLite!
    let t1_id = snap
        .tabs
        .iter()
        .find(|t| t.id != t2_id)
        .unwrap()
        .id
        .clone();
    c2.send(ClientMsg::Action(CommandAction::FocusTab(t1_id)))
        .await;
    c2.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.focused_split == sid1)
    })
    .await;

    c2.send(ClientMsg::SearchScrollback {
        split_id: sid1.clone(),
        query: "REBOOT_SURVIVE_XYZ".into(),
        mode: SearchMode::Plain,
    })
    .await;
    c2.wait_until(Duration::from_secs(2), |cl| cl.search_results.is_some())
        .await;
    assert!(
        !c2.search_results.as_ref().unwrap().is_empty(),
        "hydrated scrollback should contain REBOOT_SURVIVE_XYZ"
    );

    // Test TOML hot-reload
    std::fs::write(
        &h.cfg,
        r#"
theme = "catppuccin-mocha"
[archive]
enabled = true
idle_timeout = "2h"
retention = "14d"
"#,
    )
    .unwrap();

    c2.wait_until(Duration::from_secs(4), |cl| {
        cl.config_updates
            .iter()
            .any(|cfg| cfg.theme == "catppuccin-mocha")
    })
    .await;

    let _ = Path::new(&h.sock);
}

#[tokio::test]
async fn m6_paste_scroll_bottom_mouse_mode_and_interactive_tui() {
    let h = DaemonHarness::new(None);
    let mut c = h.connect(80, 12).await;
    let sid = c.snapshot.as_ref().unwrap().focused_split.clone();

    // 1. Bracketed paste off -> raw paste executes cleanly
    c.send(ClientMsg::Paste {
        split_id: sid.clone(),
        text: "echo PASTE_RAW_OK\n".into(),
    })
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.split_text(&sid).contains("PASTE_RAW_OK")
    })
    .await;

    // 2. Bracketed paste on -> Paste wraps in \x1b[200~...\x1b[201~]
    c.send(ClientMsg::InputBytes {
        split_id: sid.clone(),
        // Split the marker across shell quotes so the terminal's echoed command
        // cannot satisfy the wait before `printf` enables bracketed paste.
        bytes: b"printf '\\033[?2004hREADY''_BP\\n'; cat -v\n".to_vec(),
    })
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.split_text(&sid).contains("READY_BP")
    })
    .await;

    c.send(ClientMsg::Paste {
        split_id: sid.clone(),
        text: "BP_OK\n".into(),
    })
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.split_text(&sid).contains("^[[200~BP_OK")
    })
    .await;

    // Exit cat -v and disable bracketed paste
    c.send(ClientMsg::InputBytes {
        split_id: sid.clone(),
        bytes: vec![0x03],
    })
    .await;
    c.send(ClientMsg::InputBytes {
        split_id: sid.clone(),
        bytes: b"printf '\\033[?2004l'\n".to_vec(),
    })
    .await;

    // 3. Scroll up then type -> snaps display_offset back to 0
    c.send(ClientMsg::InputBytes {
        split_id: sid.clone(),
        bytes: b"i=1; while [ $i -le 30 ]; do echo \"L_$i\"; i=$((i+1)); done\n".to_vec(),
    })
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.split_text(&sid).contains("L_30")
    })
    .await;

    c.send(ClientMsg::ScrollViewport {
        split_id: sid.clone(),
        delta: 5,
    })
    .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.display_offsets.get(&sid).copied().unwrap_or(0) > 0
    })
    .await;

    c.send(ClientMsg::InputBytes {
        split_id: sid.clone(),
        bytes: b"\n".to_vec(),
    })
    .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.display_offsets.get(&sid).copied().unwrap_or(1) == 0
    })
    .await;

    // 4. Inner mouse mode tracking propagates via StateDelta
    c.send(ClientMsg::InputBytes {
        split_id: sid.clone(),
        bytes: b"printf '\\033[?1000h\\033[?1006h'\n".to_vec(),
    })
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.splits[0].mouse_mode == MouseMode::Sgr)
    })
    .await;

    c.send(ClientMsg::Detach).await;
    drop(c);

    // 5. Real interactive TUI client inside a real POSIX PTY
    let pty = nix::pty::openpty(
        Some(&nix::pty::Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }),
        None,
    )
    .expect("openpty");
    let master_fd = Arc::new(pty.master);
    let slave_fd = pty.slave;
    let master_raw = master_fd.as_raw_fd();
    let slave_raw = slave_fd.as_raw_fd();

    let mut cmd = Command::new(bin_path());
    cmd.env("TERM", "xterm-256color")
        .env_remove("TERMUL")
        .env("TERMUL_NO_SETUP_KEYS_PROMPT", "1")
        .env("TERMUL_SOCKET", &h.sock)
        .env("TERMUL_DB", &h.db)
        .env("TERMUL_CONFIG", &h.cfg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(move || {
            libc::close(master_raw);
            libc::setsid();
            libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0);
            libc::dup2(slave_raw, 0);
            libc::dup2(slave_raw, 1);
            libc::dup2(slave_raw, 2);
            if slave_raw > 2 {
                libc::close(slave_raw);
            }
            Ok(())
        });
    }
    let tui_child = ChildGuard::new(cmd.spawn().expect("spawn interactive termul"));
    drop(slave_fd);

    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let cap_clone = Arc::clone(&captured);
    let reader_fd = Arc::clone(&master_fd);
    let reader_handle = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            let n = unsafe {
                libc::read(
                    reader_fd.as_raw_fd(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n > 0 {
                cap_clone
                    .lock()
                    .unwrap()
                    .extend_from_slice(&buf[..n as usize]);
            } else {
                break;
            }
        }
    });

    // Wait for TUI to render the "main" tab bar
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let ok = {
            let guard = captured.lock().unwrap();
            String::from_utf8_lossy(&guard).contains("main")
        };
        if ok {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "TUI did not render tab bar; captured {} bytes: {:?}",
            captured.lock().unwrap().len(),
            String::from_utf8_lossy(&captured.lock().unwrap())
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Connect an observer client to verify Ctrl+Space c, Ctrl+Space 1, Ctrl+Space 0
    let mut obs = h.connect(80, 24).await;
    assert_eq!(obs.snapshot.as_ref().unwrap().tabs.len(), 1);

    // Send Ctrl+Space c (new tab) to interactive TUI
    let write_pty = |bytes: &[u8]| {
        unsafe {
            libc::write(
                master_fd.as_raw_fd(),
                bytes.as_ptr() as *const libc::c_void,
                bytes.len(),
            );
        }
    };
    write_pty(b"\x00c");
    obs.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.tabs.len() == 2)
    })
    .await;
    let first_tab_id = obs.snapshot.as_ref().unwrap().tabs[0].id.clone();
    let last_tab_id = obs.snapshot.as_ref().unwrap().tabs[1].id.clone();

    // Ctrl+Space 1 -> jumps to first tab
    write_pty(b"\x001");
    obs.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.active_tab == first_tab_id)
    })
    .await;

    // Ctrl+Space 0 -> jumps to last tab
    write_pty(b"\x000");
    obs.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.active_tab == last_tab_id)
    })
    .await;

    // Ctrl+Space d -> detaches interactive TUI cleanly
    write_pty(b"\x00d");
    let status = tokio::task::spawn_blocking(move || tui_child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success(), "interactive TUI exited with {status}");
    drop(master_fd);
    let _ = reader_handle.join();
}

async fn spawn_interactive_pty_client(
    h: &DaemonHarness,
    cols: u16,
    rows: u16,
) -> (
    ChildGuard,
    Arc<std::os::fd::OwnedFd>,
    Arc<Mutex<Vec<u8>>>,
    std::thread::JoinHandle<()>,
) {
    let pty = nix::pty::openpty(
        Some(&nix::pty::Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }),
        None,
    )
    .expect("openpty");
    let master_fd = Arc::new(pty.master);
    let slave_fd = pty.slave;
    let master_raw = master_fd.as_raw_fd();
    let slave_raw = slave_fd.as_raw_fd();

    let mut cmd = Command::new(bin_path());
    cmd.env("TERM", "xterm-256color")
        .env_remove("TERMUL")
        .env("TERMUL_NO_SETUP_KEYS_PROMPT", "1")
        .env("TERMUL_SOCKET", &h.sock)
        .env("TERMUL_DB", &h.db)
        .env("TERMUL_CONFIG", &h.cfg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(move || {
            libc::close(master_raw);
            libc::setsid();
            libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0);
            libc::dup2(slave_raw, 0);
            libc::dup2(slave_raw, 1);
            libc::dup2(slave_raw, 2);
            if slave_raw > 2 {
                libc::close(slave_raw);
            }
            Ok(())
        });
    }
    let child = ChildGuard::new(cmd.spawn().expect("spawn interactive termul"));
    drop(slave_fd);

    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let cap_clone = Arc::clone(&captured);
    let reader_fd = Arc::clone(&master_fd);
    let reader_handle = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            let n = unsafe {
                libc::read(
                    reader_fd.as_raw_fd(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n > 0 {
                cap_clone
                    .lock()
                    .unwrap()
                    .extend_from_slice(&buf[..n as usize]);
            } else {
                break;
            }
        }
    });

    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let ok = {
            let guard = captured.lock().unwrap();
            String::from_utf8_lossy(&guard).contains("main")
        };
        if ok {
            break;
        }
        if Instant::now() >= deadline {
            let guard = captured.lock().unwrap();
            panic!(
                "TUI did not render tab bar; captured {} bytes: {:?}",
                guard.len(),
                String::from_utf8_lossy(&guard)
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    (child, master_fd, captured, reader_handle)
}

#[tokio::test]
async fn m7_large_screen_rapid_new_tabs_and_reattach() {
    let h = DaemonHarness::new(None);
    let (c1, m1, _cap1, rh1) = spawn_interactive_pty_client(&h, 200, 55).await;

    let mut obs = h.connect(200, 55).await;
    assert_eq!(obs.snapshot.as_ref().unwrap().tabs.len(), 1);

    let write_pty = |fd: &Arc<std::os::fd::OwnedFd>, bytes: &[u8]| unsafe {
        libc::write(
            fd.as_raw_fd(),
            bytes.as_ptr() as *const libc::c_void,
            bytes.len(),
        );
    };

    // Rapidly press Ctrl+Space c 8 times -> 9 active tabs (large GridDamage frames alongside 8ms tick)
    for _ in 0..8 {
        write_pty(&m1, b"\x00c");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    obs.wait_until(Duration::from_secs(4), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.tabs.len() == 9)
    })
    .await;

    let first_tab = obs.snapshot.as_ref().unwrap().tabs[0].id.clone();
    let last_tab = obs.snapshot.as_ref().unwrap().tabs[8].id.clone();

    write_pty(&m1, b"\x001");
    obs.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.active_tab == first_tab)
    })
    .await;

    write_pty(&m1, b"\x000");
    obs.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.active_tab == last_tab)
    })
    .await;

    // Detach first client
    write_pty(&m1, b"\x00d");
    let st1 = tokio::task::spawn_blocking(move || c1.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(st1.success(), "first TUI client exited with {st1}");
    drop(m1);
    let _ = rh1.join();

    // Reattach second interactive TUI client at large 200x55 size (triggers large Welcome + GridDamage)
    let (c2, m2, _cap2, rh2) = spawn_interactive_pty_client(&h, 200, 55).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    // Confirm second client is still alive & responds to Ctrl+Space c
    write_pty(&m2, b"\x00c");
    obs.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.tabs.len() == 10)
    })
    .await;

    write_pty(&m2, b"\x00d");
    let st2 = tokio::task::spawn_blocking(move || c2.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(st2.success(), "reattached TUI client exited with {st2}");
    drop(m2);
    let _ = rh2.join();
}

#[tokio::test]
async fn m8_kill_server_graceful_and_stale_socket() {
    let mut h = DaemonHarness::new(None);
    let pid_file = h.sock.with_extension("pid");
    assert!(pid_file.exists(), "daemon should write pid file");

    // 1. Kill running server synchronously via CLI
    let out = Command::new(bin_path())
        .arg("kill-server")
        .env("TERMUL_SOCKET", &h.sock)
        .env("TERMUL_DB", &h.db)
        .env("TERMUL_CONFIG", &h.cfg)
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Stopped termul server"), "got: {stdout}");
    assert!(!h.sock.exists());
    assert!(!pid_file.exists());
    h.stop_daemon_wait();

    // 2. Kill again when nothing is running
    let out2 = Command::new(bin_path())
        .arg("kill-server")
        .env("TERMUL_SOCKET", &h.sock)
        .env("TERMUL_DB", &h.db)
        .env("TERMUL_CONFIG", &h.cfg)
        .output()
        .unwrap();
    assert!(out2.status.success());
    assert!(String::from_utf8_lossy(&out2.stdout).contains("No termul server running"));

    // 3. Stale socket cleanup
    std::fs::write(&h.sock, b"stale").unwrap();
    let out3 = Command::new(bin_path())
        .arg("kill-server")
        .env("TERMUL_SOCKET", &h.sock)
        .env("TERMUL_DB", &h.db)
        .env("TERMUL_CONFIG", &h.cfg)
        .output()
        .unwrap();
    assert!(out3.status.success());
    assert!(String::from_utf8_lossy(&out3.stdout).contains("Cleaned up stale"));
    assert!(!h.sock.exists());
}

#[tokio::test]
async fn m9_cli_oneshot_no_resize_and_sigterm_terminal_restore() {
    // 1. `termul ls` when no daemon is running must NOT spawn a daemon
    let isolated = std::env::temp_dir().join(format!("termul-ls-empty-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&isolated).unwrap();
    let empty_sock = isolated.join("termul.sock");
    let ls_empty = Command::new(bin_path())
        .arg("ls")
        .env("TERMUL_SOCKET", &empty_sock)
        .env("TERMUL_DB", isolated.join("state.db"))
        .env("TERMUL_CONFIG", isolated.join("config.toml"))
        .output()
        .unwrap();
    assert!(ls_empty.status.success());
    assert!(String::from_utf8_lossy(&ls_empty.stdout).contains("No termul server running"));
    assert!(!empty_sock.exists(), "`termul ls` must not auto-spawn daemon");
    let _ = std::fs::remove_dir_all(&isolated);

    // 2. Start daemon and interactive PTY client at 120x35
    let h = DaemonHarness::new(None);
    let (tui_child, master_fd, captured, rh) = spawn_interactive_pty_client(&h, 120, 35).await;
    let mut obs = h.connect(120, 35).await;

    // 3. Headless CLI `termul tab new --title cli-job --cmd sh -c "echo CLI_OK; sleep 10"`
    //    must work and NOT resize the active interactive client's splits to 80x24.
    let tab_out = Command::new(bin_path())
        .args([
            "tab",
            "new",
            "--title",
            "cli-job",
            "--cmd",
            "sh",
            "-c",
            "echo CLI_OK; sleep 10",
        ])
        .env("TERMUL_SOCKET", &h.sock)
        .env("TERMUL_DB", &h.db)
        .env("TERMUL_CONFIG", &h.cfg)
        .output()
        .unwrap();
    assert!(
        tab_out.status.success(),
        "tab new failed: stderr={}",
        String::from_utf8_lossy(&tab_out.stderr)
    );
    obs.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.tabs.iter().any(|t| t.title == "cli-job"))
    })
    .await;
    let snap = obs.snapshot.as_ref().unwrap();
    assert_eq!(snap.splits[0].rect.width, 118);
    assert_eq!(snap.splits[0].rect.height, 33);

    // 4. `termul ls` lists the running window and new tab
    let ls_out = Command::new(bin_path())
        .arg("ls")
        .env("TERMUL_SOCKET", &h.sock)
        .env("TERMUL_DB", &h.db)
        .env("TERMUL_CONFIG", &h.cfg)
        .output()
        .unwrap();
    assert!(ls_out.status.success());
    let ls_text = String::from_utf8_lossy(&ls_out.stdout);
    assert!(ls_text.contains("main"));
    assert!(ls_text.contains("cli-job"));

    // 5. `SIGTERM` to interactive PTY client restores terminal (LeaveAlternateScreen + DisableMouseCapture)
    let pid = tui_child.id() as libc::pid_t;
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let st = tokio::task::spawn_blocking(move || tui_child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(st.success(), "client should exit cleanly on SIGTERM, got {st}");
    drop(master_fd);
    let _ = rh.join();
    let output_str = String::from_utf8_lossy(&captured.lock().unwrap()).into_owned();
    assert!(
        output_str.contains("\x1b[?1049l"),
        "expected LeaveAlternateScreen on SIGTERM"
    );
    assert!(
        output_str.contains("\x1b[?1000l"),
        "expected DisableMouseCapture on SIGTERM"
    );
}

#[tokio::test]
async fn nested_termul_guard_and_window_crud_cli() {
    let h = DaemonHarness::new(None);
    let _c = h.connect(100, 30).await;

    // 1. Inside a termul split (`TERMUL=1`), interactive launch is blocked by default.
    let nested_err = Command::new(bin_path())
        .env("TERMUL", "1")
        .env("TERMUL_SOCKET", &h.sock)
        .env("TERMUL_DB", &h.db)
        .env("TERMUL_CONFIG", &h.cfg)
        .output()
        .unwrap();
    assert!(!nested_err.status.success(), "nested termul must fail");
    let stderr = String::from_utf8_lossy(&nested_err.stderr);
    assert!(
        stderr.contains("--allow-nested"),
        "expected --allow-nested hint in stderr, got: {stderr}"
    );

    // 2. Non-interactive CLI subcommands (including window CRUD) MUST work with `TERMUL=1`.
    let run_cli = |args: &[&str]| {
        Command::new(bin_path())
            .args(args)
            .env("TERMUL", "1")
            .env("TERMUL_SOCKET", &h.sock)
            .env("TERMUL_DB", &h.db)
            .env("TERMUL_CONFIG", &h.cfg)
            .output()
            .unwrap()
    };

    let out_new = run_cli(&["window", "new", "work"]);
    assert!(
        out_new.status.success(),
        "window new failed: {}",
        String::from_utf8_lossy(&out_new.stderr)
    );

    let out_list = run_cli(&["window", "list"]);
    assert!(out_list.status.success());
    let list_str = String::from_utf8_lossy(&out_list.stdout);
    assert!(list_str.contains("main"));
    assert!(list_str.contains("work"));

    let out_rename = run_cli(&["window", "rename", "work", "dev"]);
    assert!(
        out_rename.status.success(),
        "window rename failed: {}",
        String::from_utf8_lossy(&out_rename.stderr)
    );

    let out_switch = run_cli(&["window", "switch", "dev"]);
    assert!(
        out_switch.status.success(),
        "window switch failed: {}",
        String::from_utf8_lossy(&out_switch.stderr)
    );

    let out_list2 = run_cli(&["window", "list"]);
    assert!(out_list2.status.success());
    let list_str2 = String::from_utf8_lossy(&out_list2.stdout);
    assert!(list_str2.contains("* dev"));

    let out_del = run_cli(&["window", "delete", "dev"]);
    assert!(
        out_del.status.success(),
        "window delete failed: {}",
        String::from_utf8_lossy(&out_del.stderr)
    );

    let out_list3 = run_cli(&["window", "list"]);
    let list_str3 = String::from_utf8_lossy(&out_list3.stdout);
    assert!(list_str3.contains("main"));
    assert!(!list_str3.contains("dev"));

    // Deleting the last remaining window ("main") must fail cleanly.
    let out_del_last = run_cli(&["window", "delete", "main"]);
    assert!(!out_del_last.status.success());
}

#[tokio::test]
async fn quit_last_session_closes_window_and_status_bar_four_positions() {
    use termul_core::Rect;

    let mut h = DaemonHarness::new(None);
    let mut c = h.connect(100, 30).await;

    // 1. Default status bar is Bottom with default outer padding (1, 1, 1, 0): content at (1, 0, 98, 28)
    assert_eq!(c.snapshot.as_ref().unwrap().splits[0].rect, Rect::new(1, 0, 98, 28));

    // 2. CLI `termul status-bar left|right|top|bottom` dynamically repositions splits
    for (arg, expected_rect) in [
        ("left", Rect::new(25, 0, 74, 29)),
        ("right", Rect::new(1, 0, 74, 29)),
        ("top", Rect::new(1, 1, 98, 28)),
        ("bottom", Rect::new(1, 0, 98, 28)),
    ] {
        let out = Command::new(bin_path())
            .args(["status-bar", arg])
            .env("TERMUL_SOCKET", &h.sock)
            .env("TERMUL_DB", &h.db)
            .env("TERMUL_CONFIG", &h.cfg)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "status-bar {arg} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        c.wait_until(Duration::from_secs(2), |cl| {
            cl.snapshot
                .as_ref()
                .is_some_and(|s| s.splits.first().is_some_and(|sp| sp.rect == expected_rect))
        })
        .await;
    }

    // 2b. Live padding update via UpdateConfig persists and resizes splits
    let zero_pad_cfg = Config {
        padding: PaddingConfig::ZERO,
        ..Config::default()
    };
    c.send(ClientMsg::Action(CommandAction::UpdateConfig(Box::new(
        zero_pad_cfg,
    ))))
    .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.splits.first().is_some_and(|sp| sp.rect == Rect::new(0, 0, 100, 29)))
    })
    .await;
    assert_eq!(
        Config::from_toml_str(&std::fs::read_to_string(&h.cfg).unwrap())
            .unwrap()
            .padding,
        PaddingConfig::ZERO
    );

    // 3. Create second window "second", exit its last shell -> closes "second" & migrates back to "main"
    c.send(ClientMsg::Action(CommandAction::CreateWindow {
        name: "second".into(),
    }))
    .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.window_name == "second" && s.windows.len() == 2)
    })
    .await;

    let sid_second = c.snapshot.as_ref().unwrap().focused_split.clone();
    c.send(ClientMsg::InputBytes {
        split_id: sid_second,
        bytes: b"exit\n".to_vec(),
    })
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.window_name == "main" && s.windows.len() == 1)
    })
    .await;

    // 4. Exit last shell of the final remaining window ("main") -> client receives Detached & daemon exits
    let sid_main = c.snapshot.as_ref().unwrap().focused_split.clone();
    c.send(ClientMsg::InputBytes {
        split_id: sid_main,
        bytes: b"exit\n".to_vec(),
    })
    .await;

    let deadline = Instant::now() + Duration::from_secs(4);
    let mut detached = false;
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(100), c.rx.recv()).await {
            Ok(Some(ServerMsg::Detached)) => {
                detached = true;
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => {
                if !h.sock.exists() {
                    detached = true;
                    break;
                }
            }
        }
    }
    assert!(detached, "exiting last shell in last window must detach client");
    h.stop_daemon_wait();
}

#[tokio::test]
async fn favorite_crud_pin_all_window_last_and_settings_config_file_e2e() {
    use termul_core::Config;

    let h = DaemonHarness::new(None);
    let mut c = h.connect(100, 30).await;

    let run_cli = |args: &[&str]| {
        Command::new(bin_path())
            .args(args)
            .env("TERMUL", "1")
            .env("TERMUL_SOCKET", &h.sock)
            .env("TERMUL_DB", &h.db)
            .env("TERMUL_CONFIG", &h.cfg)
            .output()
            .unwrap()
    };

    // 1. Create a second tab, run `termul tab pin-all`, confirm both pinned
    c.send(ClientMsg::Action(CommandAction::NewTab {
        title: Some("second".into()),
        cmd: None,
    }))
    .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.tabs.len() == 2)
    })
    .await;
    let pin_out = run_cli(&["tab", "pin-all"]);
    assert!(
        pin_out.status.success(),
        "tab pin-all failed: {}",
        String::from_utf8_lossy(&pin_out.stderr)
    );
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.tabs.len() == 2 && s.tabs.iter().all(|t| t.pinned))
    })
    .await;

    // 2. Favorite CLI CRUD: save -> list -> rename -> delete
    let fav_save = run_cli(&["fav", "save", "my-fav"]);
    assert!(
        fav_save.status.success(),
        "fav save failed: {}",
        String::from_utf8_lossy(&fav_save.stderr)
    );
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.favorites.iter().any(|f| f.name == "my-fav"))
    })
    .await;

    let fav_list = run_cli(&["fav", "list"]);
    assert!(fav_list.status.success());
    assert!(String::from_utf8_lossy(&fav_list.stdout).contains("my-fav"));

    let fav_ren = run_cli(&["fav", "rename", "my-fav", "renamed-fav"]);
    assert!(
        fav_ren.status.success(),
        "fav rename failed: {}",
        String::from_utf8_lossy(&fav_ren.stderr)
    );
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.favorites.iter().any(|f| f.name == "renamed-fav"))
    })
    .await;

    let fav_del = run_cli(&["fav", "delete", "renamed-fav"]);
    assert!(
        fav_del.status.success(),
        "fav delete failed: {}",
        String::from_utf8_lossy(&fav_del.stderr)
    );
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.favorites.is_empty())
    })
    .await;

    // 3. Create window "ops", switch to "ops", then `termul window last` jumps back to "main"
    let wnew = run_cli(&["window", "new", "ops"]);
    assert!(wnew.status.success());
    let wswitch = run_cli(&["window", "switch", "ops"]);
    assert!(wswitch.status.success());
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.window_name == "ops")
    })
    .await;

    let wlast = run_cli(&["window", "last"]);
    assert!(
        wlast.status.success(),
        "window last failed: {}",
        String::from_utf8_lossy(&wlast.stderr)
    );
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.window_name == "main")
    })
    .await;

    // 4. UpdateConfig saves to isolated TERMUL_CONFIG and OpenConfigFile opens a "config.toml" tab
    let updated_cfg = Config {
        theme: "rose-pine".to_string(),
        ..Default::default()
    };
    c.send(ClientMsg::Action(CommandAction::UpdateConfig(Box::new(
        updated_cfg,
    ))))
    .await;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline
        && !std::fs::read_to_string(&h.cfg)
            .ok()
            .and_then(|s| Config::from_toml_str(&s).ok())
            .is_some_and(|cfg| cfg.theme == "rose-pine")
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(h.cfg.exists(), "UpdateConfig must write TERMUL_CONFIG");
    assert_eq!(
        Config::from_toml_str(&std::fs::read_to_string(&h.cfg).unwrap())
            .unwrap()
            .theme,
        "rose-pine"
    );

    c.send(ClientMsg::Action(CommandAction::OpenConfigFile)).await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.tabs.iter().any(|t| t.title == "config.toml"))
    })
    .await;
}

#[tokio::test]
async fn scrollback_mode_e2e() {
    let h = DaemonHarness::new(None);
    let mut c = h.connect(80, 12).await;
    let sid = c.snapshot.as_ref().unwrap().focused_split.clone();

    // Generate enough lines to create scrollback history
    c.send(ClientMsg::InputBytes {
        split_id: sid.clone(),
        bytes: b"i=1; while [ $i -le 40 ]; do echo \"SB_LINE_${i}\"; i=$((i+1)); done\n".to_vec(),
    })
    .await;
    c.wait_until(Duration::from_secs(4), |cl| {
        cl.split_text(&sid).contains("SB_LINE_40")
    })
    .await;

    // 1. Enter scrollback mode with scroll_page_up = true -> display_offset & history_size > 0
    c.send(ClientMsg::Scrollback {
        split_id: sid.clone(),
        action: ScrollbackAction::Enter {
            scroll_page_up: true,
        },
    })
    .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.display_offsets.get(&sid).copied().unwrap_or(0) > 0
            && cl.history_sizes.get(&sid).copied().unwrap_or(0) > 0
    })
    .await;

    // 2. GotoHistoryTop -> display_offset reaches history_size
    c.send(ClientMsg::Scrollback {
        split_id: sid.clone(),
        action: ScrollbackAction::GotoHistoryTop,
    })
    .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        let off = cl.display_offsets.get(&sid).copied().unwrap_or(0);
        let hist = cl.history_sizes.get(&sid).copied().unwrap_or(0);
        hist > 0 && off == hist
    })
    .await;

    // 3. Toggle visual line selection -> FLAG_SELECTED emitted, then YankSelection -> ClipboardText & offset=0
    c.send(ClientMsg::Scrollback {
        split_id: sid.clone(),
        action: ScrollbackAction::ToggleSelection(ScrollbackSelectionKind::Line),
    })
    .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.selected_cells
            .get(&sid)
            .is_some_and(|cells| !cells.is_empty())
    })
    .await;

    c.send(ClientMsg::Scrollback {
        split_id: sid.clone(),
        action: ScrollbackAction::YankSelection,
    })
    .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        !cl.clipboard_texts.is_empty() && cl.display_offsets.get(&sid).copied().unwrap_or(1) == 0
    })
    .await;

    // 4. Re-enter scrollback mode + page up, then InputBytes exits scrollback mode cleanly
    c.send(ClientMsg::Scrollback {
        split_id: sid.clone(),
        action: ScrollbackAction::Enter {
            scroll_page_up: true,
        },
    })
    .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.display_offsets.get(&sid).copied().unwrap_or(0) > 0
    })
    .await;

    c.send(ClientMsg::InputBytes {
        split_id: sid.clone(),
        bytes: b"echo EXIT_SB_OK\n".to_vec(),
    })
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.display_offsets.get(&sid).copied().unwrap_or(1) == 0
            && cl.split_text(&sid).contains("EXIT_SB_OK")
    })
    .await;
}

#[tokio::test]
async fn tmux_features_e2e_pane_move_layout_focus_titles_search_extract_and_shell() {
    let custom_cfg = r#"
default_shell = "/bin/sh"
use_pane_title = true
"#;
    let h = DaemonHarness::new(Some(custom_cfg));
    let mut c = h.connect(100, 30).await;
    let tab1_id = c.snapshot.as_ref().unwrap().active_tab.clone();
    let split1_id = c.snapshot.as_ref().unwrap().focused_split.clone();

    // Verify default_shell spawned /bin/sh and supports OSC 2 pane title + output
    c.send(ClientMsg::InputBytes {
        split_id: split1_id.clone(),
        bytes: b"printf '\\033]2;custom-pane-title\\007'; echo 'URL https://termul.dev/docs commit deadbeef123'\n".to_vec(),
    })
    .await;
    c.wait_until(Duration::from_secs(4), |cl| {
        cl.split_text(&split1_id).contains("https://termul.dev/docs")
            && cl.snapshot.as_ref().is_some_and(|s| {
                s.tabs.iter().any(|t| t.id == tab1_id && t.title == "custom-pane-title")
            })
    })
    .await;

    // Regex & Preset SearchScrollback + invalid regex error + ExtractPaneItems
    c.search_results = None;
    c.send(ClientMsg::SearchScrollback {
        split_id: split1_id.clone(),
        query: String::new(),
        mode: SearchMode::Preset(SearchPreset::Url),
    })
    .await;
    c.wait_until(Duration::from_secs(2), |cl| cl.search_results.is_some())
        .await;
    assert!(c
        .search_results
        .as_ref()
        .unwrap()
        .iter()
        .any(|h| h.matched_text == "https://termul.dev/docs"));

    c.search_results = None;
    c.search_error = None;
    c.send(ClientMsg::SearchScrollback {
        split_id: split1_id.clone(),
        query: "[unclosed".into(),
        mode: SearchMode::Regex,
    })
    .await;
    c.wait_until(Duration::from_secs(2), |cl| cl.search_error.is_some())
        .await;

    c.send(ClientMsg::ExtractPaneItems {
        split_id: split1_id.clone(),
    })
    .await;
    c.wait_until(Duration::from_secs(2), |cl| cl.extracted_items.is_some())
        .await;
    assert!(c
        .extracted_items
        .as_ref()
        .unwrap()
        .iter()
        .any(|i| i.target == "https://termul.dev/docs"));

    // Create tab 2, JoinPane from tab 2 into tab 1, then CLI `focus` / `layout` / `pane break`
    c.send(ClientMsg::Action(CommandAction::NewTab {
        title: Some("tab2".into()),
        cmd: None,
    }))
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.tabs.len() == 2 && s.active_tab != tab1_id)
    })
    .await;
    let tab2_id = c.snapshot.as_ref().unwrap().active_tab.clone();
    let split2_id = c.snapshot.as_ref().unwrap().focused_split.clone();

    c.send(ClientMsg::Action(CommandAction::FocusTab(tab1_id.clone())))
        .await;
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.active_tab == tab1_id)
    })
    .await;

    c.send(ClientMsg::Action(CommandAction::JoinPane {
        source_tab: tab2_id,
        source_split: Some(split2_id.clone()),
        axis: Axis::Horizontal,
    }))
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.tabs.len() == 1 && s.splits.len() == 2 && s.focused_split == split2_id)
    })
    .await;

    let run_cli = |args: &[&str]| {
        Command::new(bin_path())
            .args(args)
            .env("TERMUL_SOCKET", &h.sock)
            .env("TERMUL_DB", &h.db)
            .env("TERMUL_CONFIG", &h.cfg)
            .env("TERMUL_NO_DAEMON_AUTOSTART", "1")
            .output()
            .expect("run termul cli")
    };

    // CLI `focus left` -> `focus last`
    assert!(run_cli(&["focus", "left"]).status.success());
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.focused_split == split1_id)
    })
    .await;
    assert!(run_cli(&["focus", "last"]).status.success());
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.focused_split == split2_id)
    })
    .await;

    // CLI `layout even-v` stacks splits vertically (top/bottom)
    assert!(run_cli(&["layout", "even-v"]).status.success());
    c.wait_until(Duration::from_secs(2), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| {
            s.splits.len() == 2 && s.splits[0].rect.x == s.splits[1].rect.x && s.splits[0].rect.y != s.splits[1].rect.y
        })
    })
    .await;

    // CLI `pane break` moves focused split into a new tab
    assert!(run_cli(&["pane", "break"]).status.success());
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.tabs.len() == 2 && s.splits.len() == 1 && s.focused_split == split2_id)
    })
    .await;
}

#[tokio::test]
async fn move_tab_to_window_e2e() {
    let h = DaemonHarness::new(None);
    let mut c = h.connect(100, 30).await;

    c.send(ClientMsg::Action(CommandAction::NewTab {
        title: Some("ops-job".into()),
        cmd: None,
    }))
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.tabs.len() == 2 && s.tabs.iter().any(|t| t.title == "ops-job"))
    })
    .await;

    let run_cli = |args: &[&str]| {
        Command::new(bin_path())
            .args(args)
            .env("TERMUL_SOCKET", &h.sock)
            .env("TERMUL_DB", &h.db)
            .env("TERMUL_CONFIG", &h.cfg)
            .env("TERMUL_NO_DAEMON_AUTOSTART", "1")
            .output()
            .expect("run termul cli")
    };

    // Moving active tab "ops-job" to a new window "ops" creates "ops" with 1 tab
    let out = run_cli(&["tab", "move", "ops"]);
    assert!(out.status.success(), "tab move ops failed: {}", String::from_utf8_lossy(&out.stderr));
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| {
            s.tabs.len() == 1
                && s.windows.iter().any(|w| w.name == "ops" && w.tab_count == 1)
        })
    })
    .await;

    // Move remaining tab with --follow into "ops" -> "ops" now has 2 tabs and becomes current
    let out2 = run_cli(&["tab", "move", "ops", "--follow"]);
    assert!(out2.status.success(), "tab move ops --follow failed: {}", String::from_utf8_lossy(&out2.stderr));
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| {
            s.window_name == "ops"
                && s.tabs.len() == 2
                && s.tabs.iter().any(|t| t.title == "ops-job")
        })
    })
    .await;
}

#[tokio::test]
async fn global_search_and_sync_typing_e2e() {
    let h = DaemonHarness::new(None);
    let mut c = h.connect(100, 30).await;

    let tab1_split = c.snapshot.as_ref().unwrap().focused_split.clone();
    c.send(ClientMsg::InputBytes {
        split_id: tab1_split.clone(),
        bytes: b"echo E2E_GLOBAL_MARKER\r".to_vec(),
    })
    .await;
    c.wait_until(Duration::from_secs(4), |cl| {
        cl.split_text(&tab1_split).contains("E2E_GLOBAL_MARKER")
    })
    .await;

    // Open a second tab and split it into 2 panes
    c.send(ClientMsg::Action(CommandAction::NewTab {
        title: Some("sync-tab".into()),
        cmd: None,
    }))
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.tabs.len() == 2 && s.tabs.iter().any(|t| t.title == "sync-tab"))
    })
    .await;

    // GlobalSearch from tab 2 finds the visible screen marker in tab 1
    c.send(ClientMsg::GlobalSearch {
        query: "E2E_GLOBAL_MARKER".into(),
    })
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.global_search_results
            .as_ref()
            .is_some_and(|(q, hits)| q == "E2E_GLOBAL_MARKER" && !hits.is_empty())
    })
    .await;
    let (_, hits) = c.global_search_results.as_ref().unwrap();
    assert!(hits.iter().any(|h| h.split_id == tab1_split));

    // Split tab 2 into 2 panes and enable Sync Typing via CLI `termul pane sync`
    c.send(ClientMsg::Action(CommandAction::Split(Axis::Horizontal)))
        .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.splits.len() == 2)
    })
    .await;
    let split_ids: Vec<SplitId> = c
        .snapshot
        .as_ref()
        .unwrap()
        .splits
        .iter()
        .map(|sp| sp.id.clone())
        .collect();
    let focused = c.snapshot.as_ref().unwrap().focused_split.clone();

    let out = Command::new(bin_path())
        .args(["pane", "sync"])
        .env("TERMUL_SOCKET", &h.sock)
        .env("TERMUL_DB", &h.db)
        .env("TERMUL_CONFIG", &h.cfg)
        .env("TERMUL_NO_DAEMON_AUTOSTART", "1")
        .output()
        .expect("run termul pane sync");
    assert!(out.status.success(), "pane sync failed: {}", String::from_utf8_lossy(&out.stderr));
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.sync_typing)
    })
    .await;

    // Type once into focused split; marker must appear in BOTH splits
    c.send(ClientMsg::InputBytes {
        split_id: focused,
        bytes: b"echo SYNC_BROADCAST_OK\r".to_vec(),
    })
    .await;
    c.wait_until(Duration::from_secs(5), |cl| {
        split_ids
            .iter()
            .all(|sid| cl.split_text(sid).contains("SYNC_BROADCAST_OK"))
    })
    .await;

    // Visible-splits search finds the on-screen marker across BOTH splits without scrollback
    c.send(ClientMsg::SearchVisibleSplits {
        query: "SYNC_BROADCAST_OK".into(),
        mode: SearchMode::Plain,
    })
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.visible_search_results
            .as_ref()
            .is_some_and(|(q, res)| q == "SYNC_BROADCAST_OK" && res.len() == 2)
    })
    .await;
}

#[tokio::test]
async fn startup_setup_keys_prompt_applies_missing_alacritty_bindings() {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let h = DaemonHarness::new(None);
    let xdg_dir = h.dir.join("xdg");
    let alacritty_dir = xdg_dir.join("alacritty");
    std::fs::create_dir_all(&alacritty_dir).unwrap();
    let alacritty_toml = alacritty_dir.join("alacritty.toml");

    // Older v1 config with 9 bindings (missing Shift+Enter / [13;2u).
    let v1_cfg = r#"# termul Cmd shortcut passthrough (CSI u)
[[keyboard.bindings]]
key = "P"
mods = "Command"
chars = "\u001b[112;9u"

[[keyboard.bindings]]
key = "P"
mods = "Command|Shift"
chars = "\u001b[112;10u"

[[keyboard.bindings]]
key = "F"
mods = "Command"
chars = "\u001b[102;9u"

[[keyboard.bindings]]
key = "F"
mods = "Command|Shift"
chars = "\u001b[102;10u"

[[keyboard.bindings]]
key = "T"
mods = "Command"
chars = "\u001b[116;9u"

[[keyboard.bindings]]
key = ","
mods = "Command"
chars = "\u001b[44;9u"

[[keyboard.bindings]]
key = "Tab"
mods = "Option"
chars = "\u001b[9;3u"

[[keyboard.bindings]]
key = "Tab"
mods = "Control"
chars = "\u001b[9;5u"

[[keyboard.bindings]]
key = "Tab"
mods = "Control|Shift"
chars = "\u001b[9;6u"
"#;
    std::fs::write(&alacritty_toml, v1_cfg).unwrap();

    let spawn_alacritty_client = || {
        let pty = nix::pty::openpty(
            Some(&nix::pty::Winsize {
                ws_row: 30,
                ws_col: 100,
                ws_xpixel: 0,
                ws_ypixel: 0,
            }),
            None,
        )
        .expect("openpty");
        let master_fd = Arc::new(pty.master);
        let slave_fd = pty.slave;
        let master_raw = master_fd.as_raw_fd();
        let slave_raw = slave_fd.as_raw_fd();

        let mut cmd = Command::new(bin_path());
        cmd.env("TERM", "xterm-256color")
            .env("ALACRITTY_WINDOW_ID", "1")
            .env("XDG_CONFIG_HOME", &xdg_dir)
            .env("TERMUL_SOCKET", &h.sock)
            .env("TERMUL_DB", &h.db)
            .env("TERMUL_CONFIG", &h.cfg)
            .env_remove("TERMUL")
            .env_remove("TERMUL_NO_SETUP_KEYS_PROMPT")
            .env_remove("SSH_CONNECTION")
            .env_remove("SSH_TTY")
            .env_remove("GHOSTTY_RESOURCES_DIR")
            .env_remove("KITTY_WINDOW_ID")
            .env_remove("TERM_PROGRAM")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(move || {
                libc::close(master_raw);
                libc::setsid();
                libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0);
                libc::dup2(slave_raw, 0);
                libc::dup2(slave_raw, 1);
                libc::dup2(slave_raw, 2);
                if slave_raw > 2 {
                    libc::close(slave_raw);
                }
                Ok(())
            });
        }
        let child = ChildGuard::new(cmd.spawn().expect("spawn interactive termul"));
        drop(slave_fd);

        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let cap_clone = Arc::clone(&captured);
        let reader_fd = Arc::clone(&master_fd);
        let reader_handle = std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                let n = unsafe {
                    libc::read(
                        reader_fd.as_raw_fd(),
                        buf.as_mut_ptr() as *mut libc::c_void,
                        buf.len(),
                    )
                };
                if n > 0 {
                    cap_clone
                        .lock()
                        .unwrap()
                        .extend_from_slice(&buf[..n as usize]);
                } else {
                    break;
                }
            }
        });
        (child, master_fd, captured, reader_handle)
    };

    let write_pty = |fd: &Arc<std::os::fd::OwnedFd>, bytes: &[u8]| unsafe {
        libc::write(
            fd.as_raw_fd(),
            bytes.as_ptr() as *const libc::c_void,
            bytes.len(),
        );
    };

    // First launch prompts for the missing Shift+Enter binding.
    let (c1, m1, cap1, rh1) = spawn_alacritty_client();
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let out = String::from_utf8_lossy(&cap1.lock().unwrap()).to_string();
        if out.contains("Update Alacritty keybindings?") && out.contains("Shift+Enter") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "did not see setup-keys prompt; captured: {:?}",
            String::from_utf8_lossy(&cap1.lock().unwrap())
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Press 'y' to apply; wait for alacritty.toml to gain [13;2u.
    write_pty(&m1, b"y");
    let apply_deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let content = std::fs::read_to_string(&alacritty_toml).unwrap_or_default();
        if content.contains("[13;2u") {
            let parsed: toml::Value = toml::from_str(&content).expect("valid merged TOML");
            assert_eq!(parsed["keyboard"]["bindings"].as_array().unwrap().len(), 10);
            break;
        }
        assert!(
            Instant::now() < apply_deadline,
            "alacritty.toml was not updated after pressing 'y': {content}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Detach cleanly with Ctrl+Space d.
    write_pty(&m1, b"\x00d");
    let st1 = tokio::task::spawn_blocking(move || c1.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(st1.success(), "first TUI exited with {st1}");
    drop(m1);
    let _ = rh1.join();

    // Second launch sees up-to-date config and does not show the prompt.
    let (c2, m2, cap2, rh2) = spawn_alacritty_client();
    let deadline2 = Instant::now() + Duration::from_secs(4);
    loop {
        let out = String::from_utf8_lossy(&cap2.lock().unwrap()).to_string();
        if out.contains("main") {
            break;
        }
        assert!(
            Instant::now() < deadline2,
            "second TUI did not render; captured: {:?}",
            String::from_utf8_lossy(&cap2.lock().unwrap())
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    write_pty(&m2, b"\x00d");
    let st2 = tokio::task::spawn_blocking(move || c2.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(st2.success(), "second TUI exited with {st2}");
    drop(m2);
    let _ = rh2.join();

    let out2 = String::from_utf8_lossy(&cap2.lock().unwrap()).to_string();
    assert!(
        !out2.contains("Update Alacritty keybindings?"),
        "setup-keys prompt should not reappear after applying"
    );
}

#[tokio::test]
async fn exit_and_close_tab_focuses_last_used_tab_e2e() {
    let h = DaemonHarness::new(None);
    let mut c = h.connect(80, 24).await;

    let t1 = c.snapshot.as_ref().unwrap().active_tab.clone();

    // Tab 2 (middle tab, skipped when jumping back from T3 -> T1)
    c.send(ClientMsg::Action(CommandAction::NewTab {
        title: Some("t2".into()),
        cmd: None,
    }))
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.tabs.len() == 2)
    })
    .await;
    let t2 = c.snapshot.as_ref().unwrap().active_tab.clone();

    // Tab 3 running `exec cat` so Ctrl+D (0x04) sends EOF and exits cleanly with zero shell prompt race
    c.send(ClientMsg::Action(CommandAction::NewTab {
        title: Some("t3-cat".into()),
        cmd: Some(vec!["exec".into(), "cat".into()]),
    }))
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.tabs.len() == 3)
    })
    .await;
    let t3 = c.snapshot.as_ref().unwrap().active_tab.clone();
    let t3_split = c.snapshot.as_ref().unwrap().focused_split.clone();

    // Focus T1 then T3 so T1 is last-used (not adjacent T2)
    c.send(ClientMsg::Action(CommandAction::FocusTab(t1.clone())))
        .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.active_tab == t1)
    })
    .await;
    c.send(ClientMsg::Action(CommandAction::FocusTab(t3.clone())))
        .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.active_tab == t3)
    })
    .await;

    // Wait briefly for `exec cat` to start, then send Ctrl+D (0x04)
    tokio::time::sleep(Duration::from_millis(150)).await;
    c.send(ClientMsg::InputBytes {
        split_id: t3_split,
        bytes: vec![0x04],
    })
    .await;
    c.wait_until(Duration::from_secs(5), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.tabs.len() == 2 && s.active_tab == t1)
    })
    .await;

    // Create T4, focus T2 then T4, then close T4 via CloseSplitOrTab (prefix + x) -> goes to T2
    c.send(ClientMsg::Action(CommandAction::NewTab {
        title: Some("t4".into()),
        cmd: None,
    }))
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.tabs.len() == 3)
    })
    .await;
    let t4 = c.snapshot.as_ref().unwrap().active_tab.clone();
    c.send(ClientMsg::Action(CommandAction::FocusTab(t2.clone())))
        .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.active_tab == t2)
    })
    .await;
    c.send(ClientMsg::Action(CommandAction::FocusTab(t4.clone())))
        .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot.as_ref().is_some_and(|s| s.active_tab == t4)
    })
    .await;

    c.send(ClientMsg::Action(CommandAction::CloseSplitOrTab {
        force: false,
    }))
    .await;
    c.wait_until(Duration::from_secs(3), |cl| {
        cl.snapshot
            .as_ref()
            .is_some_and(|s| s.tabs.len() == 2 && s.active_tab == t2)
    })
    .await;
}
