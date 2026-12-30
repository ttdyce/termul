use crate::inspector::{inspect_pty_batch, InspectTarget};
use crate::state::{ClientSession, DaemonEvent, ServerState};
use anyhow::Result;
use ccore::config_store::{read_config, watch_config};
use ccore::ipc::{DaemonSignal, DaemonSignals, DaemonSocket};
use ccore::pty::PtyEvent;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use termul_core::{now_unix_secs, Config, PtyId, SplitId};
use termul_proto::framing::{read_frame_buf, write_frame_buf};
use termul_proto::{ClientMsg, ServerMsg};
use termul_store::Store;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// Runs the termul local Unix-socket daemon until `Shutdown` or `SIGTERM`/`SIGINT`.
pub async fn run_daemon() -> Result<()> {
    let daemon_socket = DaemonSocket::bind()?;
    let sock_display = daemon_socket.socket_path().display().to_string();

    let config = match read_config() {
        Ok(Some(raw)) => match Config::from_toml_str(&raw) {
            Ok(cfg) => cfg,
            Err(err) => {
                warn!("failed to parse config: {err}; using defaults");
                Config::default()
            }
        },
        Ok(None) => Config::default(),
        Err(err) => {
            warn!("failed to read config: {err}; using defaults");
            Config::default()
        }
    };

    let store = Store::open_default()?;
    let (event_tx, mut event_rx) = mpsc::channel::<DaemonEvent>(2048);
    let (pty_tx, mut pty_rx) = mpsc::channel::<PtyEvent>(2048);
    let (cfg_tx, mut cfg_rx) = mpsc::channel::<()>(16);

    let mut state = ServerState::new(store, config, pty_tx)?;

    // Debounced config hot-reload watcher managed inside `ccore::config_store`.
    let _watcher = watch_config(cfg_tx);
    let mut signals = DaemonSignals::register()?;

    let focused_inspect_in_flight = Arc::new(AtomicBool::new(false));
    let bg_inspect_in_flight = Arc::new(AtomicBool::new(false));

    info!(
        socket = %sock_display,
        db = %ccore::paths::db_path().display(),
        "termul daemon listening"
    );

    let start = tokio::time::Instant::now();
    let mut flush_at: Option<tokio::time::Instant> = None;
    let mut last_flush = start;
    let mut next_focus_inspect: Option<tokio::time::Instant> = None;
    let mut next_bg_inspect: Option<tokio::time::Instant> =
        (!state.live_splits.is_empty()).then_some(start + Duration::from_secs(5));
    let mut archive_period =
        Duration::from_secs(state.config.archive.idle_timeout_secs().clamp(1, 60));
    let mut next_archive = start + archive_period;
    let mut next_checkpoint = start + Duration::from_secs(300);
    let mut next_retention = start + Duration::from_secs(3600);

    loop {
        let sync_inspect_timers = |state: &ServerState,
                                   focus_t: &mut Option<tokio::time::Instant>,
                                   bg_t: &mut Option<tokio::time::Instant>| {
            if state.clients.is_empty() {
                *focus_t = None;
            } else if focus_t.is_none() {
                *focus_t = Some(tokio::time::Instant::now() + Duration::from_millis(500));
            }
            if state.live_splits.is_empty() {
                *bg_t = None;
            } else if bg_t.is_none() {
                *bg_t = Some(tokio::time::Instant::now() + Duration::from_secs(5));
            }
        };

        tokio::select! {
            _ = async {
                match flush_at {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                flush_at = None;
                state.flush_dirty_grids().await;
                last_flush = tokio::time::Instant::now();
                if state.has_pending_client_sync() {
                    flush_at = Some(last_flush + Duration::from_millis(8));
                }
                if let Some(dl) = state.next_sync_flush_deadline(std::time::Instant::now()) {
                    let sync_at = tokio::time::Instant::from_std(dl);
                    flush_at = Some(flush_at.map_or(sync_at, |cur| cur.min(sync_at)));
                }
            }
            _ = async {
                match next_focus_inspect {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let targets = state.focused_split_inspect_targets();
                spawn_inspection_batch(
                    targets,
                    event_tx.clone(),
                    Arc::clone(&focused_inspect_in_flight),
                );
                let period = if state.has_recent_activity(Duration::from_secs(5)) {
                    Duration::from_millis(500)
                } else {
                    Duration::from_millis(2000)
                };
                next_focus_inspect = (!state.clients.is_empty())
                    .then_some(tokio::time::Instant::now() + period);
            }
            _ = async {
                match next_bg_inspect {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let targets = state.background_split_inspect_targets();
                spawn_inspection_batch(
                    targets,
                    event_tx.clone(),
                    Arc::clone(&bg_inspect_in_flight),
                );
                next_bg_inspect = (!state.live_splits.is_empty())
                    .then_some(tokio::time::Instant::now() + Duration::from_secs(5));
            }
            _ = tokio::time::sleep_until(next_archive) => {
                let changed = state.run_auto_archive_sweep(now_unix_secs());
                if !changed.is_empty() {
                    for wid in &changed {
                        state.activate_and_hydrate_window_tab(wid);
                    }
                    state.broadcast_all_windows().await;
                    if flush_at.is_none() {
                        flush_at = Some(
                            tokio::time::Instant::now()
                                .max(last_flush + Duration::from_millis(8)),
                        );
                    }
                }
                next_archive = tokio::time::Instant::now() + archive_period;
                sync_inspect_timers(&state, &mut next_focus_inspect, &mut next_bg_inspect);
            }
            _ = tokio::time::sleep_until(next_checkpoint) => {
                state.checkpoint_all_scrollbacks();
                next_checkpoint = tokio::time::Instant::now() + Duration::from_secs(300);
            }
            _ = tokio::time::sleep_until(next_retention) => {
                if state.run_retention_sweep() > 0 {
                    state.broadcast_all_windows().await;
                    if flush_at.is_none() {
                        flush_at = Some(
                            tokio::time::Instant::now()
                                .max(last_flush + Duration::from_millis(8)),
                        );
                    }
                }
                next_retention = tokio::time::Instant::now() + Duration::from_secs(3600);
            }
            accepted = daemon_socket.accept() => {
                match accepted {
                    Ok(stream) => {
                        let client_id = state.alloc_client_id();
                        let (tx, mut rx) = mpsc::channel::<ServerMsg>(512);
                        state.clients.insert(
                            client_id,
                            ClientSession {
                                id: client_id,
                                window_id: None,
                                cols: 80,
                                rows: 24,
                                tx,
                                interactive: false,
                                needs_full_sync: false,
                                needs_state_delta: false,
                            },
                        );

                        let (mut reader, mut writer) = stream.into_split();
                        tokio::spawn(async move {
                            let mut wbuf = Vec::new();
                            while let Some(msg) = rx.recv().await {
                                if write_frame_buf(&mut writer, &msg, &mut wbuf).await.is_err() {
                                    break;
                                }
                            }
                        });

                        let ev_tx = event_tx.clone();
                        tokio::spawn(async move {
                            let mut rbuf = Vec::new();
                            while let Ok(Some(msg)) =
                                read_frame_buf::<_, ClientMsg>(&mut reader, &mut rbuf).await
                            {
                                if ev_tx
                                    .send(DaemonEvent::ClientMsg { client_id, msg })
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            let _ = ev_tx.send(DaemonEvent::ClientDisconnected { client_id }).await;
                        });
                        sync_inspect_timers(&state, &mut next_focus_inspect, &mut next_bg_inspect);
                    }
                    Err(err) => {
                        warn!("accept error: {err}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            Some(pty_ev) = pty_rx.recv() => {
                match pty_ev {
                    PtyEvent::Output { split_id, pty_id, bytes } => {
                        state.handle_pty_output(&SplitId::from(split_id), PtyId(pty_id), &bytes);
                    }
                    PtyEvent::Exited { split_id, pty_id } => {
                        state.handle_pty_exited(&SplitId::from(split_id), PtyId(pty_id)).await;
                        if state.shutdown_requested {
                            info!("last window closed; shutting down daemon");
                            break;
                        }
                    }
                }
                sync_inspect_timers(&state, &mut next_focus_inspect, &mut next_bg_inspect);
                if flush_at.is_none() {
                    flush_at = Some(
                        tokio::time::Instant::now()
                            .max(last_flush + Duration::from_millis(8)),
                    );
                }
            }
            Some(()) = cfg_rx.recv() => {
                debug!("reloading config after file change");
                let _ = state.reload_config().await;
                if let Some(secs) = state.pending_archive_secs.take() {
                    archive_period = Duration::from_secs(secs);
                    next_archive = tokio::time::Instant::now() + archive_period;
                }
                sync_inspect_timers(&state, &mut next_focus_inspect, &mut next_bg_inspect);
                if flush_at.is_none() {
                    flush_at = Some(
                        tokio::time::Instant::now()
                            .max(last_flush + Duration::from_millis(8)),
                    );
                }
            }
            Some(ev) = event_rx.recv() => {
                let mut should_flush = false;
                match ev {
                    DaemonEvent::ClientMsg { client_id, msg } => {
                        state.handle_client_msg(client_id, msg).await;
                        if let Some(secs) = state.pending_archive_secs.take() {
                            archive_period = Duration::from_secs(secs);
                            next_archive = tokio::time::Instant::now() + archive_period;
                        }
                        if state.shutdown_requested {
                            info!("shutdown requested; checkpointing state");
                            break;
                        }
                        should_flush = true;
                    }
                    DaemonEvent::ClientDisconnected { client_id } => {
                        state.handle_client_disconnected(client_id);
                    }
                    DaemonEvent::InspectionResult { split_id, pty_id, inspection } => {
                        should_flush = state
                            .apply_inspection_result(&split_id, pty_id, inspection)
                            .await;
                    }
                    DaemonEvent::ShutdownRequested => {
                        info!("shutdown requested; checkpointing state");
                        break;
                    }
                }
                sync_inspect_timers(&state, &mut next_focus_inspect, &mut next_bg_inspect);
                if should_flush && flush_at.is_none() {
                    flush_at = Some(
                        tokio::time::Instant::now()
                            .max(last_flush + Duration::from_millis(8)),
                    );
                }
            }
            sig = signals.next() => {
                match sig {
                    DaemonSignal::Hangup => {
                        debug!("ignoring SIGHUP in daemon");
                    }
                    DaemonSignal::Terminate => {
                        info!("received SIGTERM; checkpointing and shutting down");
                        break;
                    }
                    DaemonSignal::Interrupt => {
                        info!("received SIGINT; checkpointing and shutting down");
                        break;
                    }
                }
            }
        }
    }

    daemon_socket
        .shutdown_and_cleanup(|| {
            state.checkpoint_all_scrollbacks();
            state.sighup_all_ptys();
        })
        .await;
    Ok(())
}

struct InFlightGuard(Arc<AtomicBool>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn spawn_inspection_batch(
    targets: Vec<InspectTarget>,
    event_tx: mpsc::Sender<DaemonEvent>,
    in_flight: Arc<AtomicBool>,
) {
    if targets.is_empty() {
        return;
    }
    if in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    tokio::task::spawn_blocking(move || {
        let _guard = InFlightGuard(in_flight);
        let results = inspect_pty_batch(&targets);
        for (split_id, pty_id, inspection) in results {
            if event_tx
                .blocking_send(DaemonEvent::InspectionResult {
                    split_id,
                    pty_id,
                    inspection,
                })
                .is_err()
            {
                break;
            }
        }
    });
}
