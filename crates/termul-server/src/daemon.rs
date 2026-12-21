use crate::inspector::{inspect_pty_batch, InspectTarget};
use crate::state::{ClientSession, DaemonEvent, ServerState};
use anyhow::{Context, Result};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use termul_core::{
    config_path, db_path, now_unix_secs, pid_path_for_socket, socket_path,
    socket_path_within_limit, Config,
};
use termul_proto::framing::{read_frame_buf, write_frame_buf};
use termul_proto::{ClientMsg, ServerMsg};
use termul_store::Store;
use tokio::net::UnixListener;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{mpsc, Notify};
use tracing::{debug, info, warn};

fn lock_path_for_socket(sock: &Path) -> PathBuf {
    if sock.extension() == Some(OsStr::new("sock")) {
        sock.with_extension("lock")
    } else {
        let mut os = OsString::from(sock.as_os_str());
        os.push(".lock");
        PathBuf::from(os)
    }
}

#[derive(Debug)]
struct DaemonLock(OwnedFd);

impl Drop for DaemonLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Acquires an exclusive non-blocking advisory `flock` on `lock_path` with `O_CLOEXEC`
/// so two concurrent daemon startups never race on stale socket unlinking or SQLite access.
fn acquire_daemon_lock(lock_path: &Path) -> Result<DaemonLock> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC)
        .open(lock_path)
        .with_context(|| format!("failed to open daemon lock file {}", lock_path.display()))?;

    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK)
            || err.raw_os_error() == Some(libc::EAGAIN)
        {
            anyhow::bail!("termul daemon is already running (lock held at {})", lock_path.display());
        }
        return Err(err).context("flock failed on daemon lock file");
    }

    Ok(DaemonLock(OwnedFd::from(file)))
}

/// Binds a Unix socket with restrictive umask (`0o077`) so the socket is never momentarily
/// world-accessible before `set_permissions(0o600)`.
fn bind_socket_private(sock: &Path) -> Result<UnixListener> {
    let prev_umask = unsafe { libc::umask(0o077) };
    let res = UnixListener::bind(sock);
    unsafe {
        libc::umask(prev_umask);
    }
    let listener = res.with_context(|| format!("failed to bind unix socket {}", sock.display()))?;
    let _ = std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o600));
    Ok(listener)
}

/// Runs the termul Unix-socket daemon until `Shutdown` or `SIGTERM`/`SIGINT`.
pub async fn run_daemon() -> Result<()> {
    let sock = socket_path();
    if !socket_path_within_limit(&sock) {
        anyhow::bail!(
            "socket path is {} bytes, exceeding this platform's {}-byte Unix socket limit: {}",
            sock.as_os_str().as_encoded_bytes().len(),
            termul_core::paths::MAX_SOCKET_PATH_BYTES,
            sock.display()
        );
    }
    let db = db_path();
    let cfg_path = config_path();
    let pid_file = pid_path_for_socket(&sock);
    let lock_file = lock_path_for_socket(&sock);

    if let Some(parent) = sock.parent() {
        termul_core::paths::ensure_dir_mode(parent, 0o700)?;
    }

    // Hold exclusive flock for the lifetime of the daemon to eliminate startup TOCTOU races.
    let _daemon_lock = acquire_daemon_lock(&lock_file)?;

    if sock.symlink_metadata().is_ok() {
        if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
            anyhow::bail!("termul daemon is already running at {}", sock.display());
        }
        let _ = std::fs::remove_file(&sock);
    }

    let listener = bind_socket_private(&sock)?;
    let _ = std::fs::write(&pid_file, std::process::id().to_string());
    let _ = std::fs::set_permissions(&pid_file, std::fs::Permissions::from_mode(0o600));

    let config = Config::load_from_path(&cfg_path);
    let store = Store::open(&db)?;
    let (event_tx, mut event_rx) = mpsc::channel::<DaemonEvent>(2048);

    let mut state = ServerState::new(store, config, event_tx.clone())?;

    // Debounced config hot-reload watcher (watches parent dir + symlink target if applicable).
    let _watcher = start_config_watcher(&cfg_path, event_tx.clone());

    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    // Ignore SIGHUP so closing the launching terminal does not kill the background daemon.
    let mut sighup = signal(SignalKind::hangup())?;

    let focused_inspect_in_flight = Arc::new(AtomicBool::new(false));
    let bg_inspect_in_flight = Arc::new(AtomicBool::new(false));

    info!(socket = %sock.display(), db = %db.display(), "termul daemon listening");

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
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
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
                        // Back off on transient accept errors (e.g. EMFILE/ENFILE) to avoid a 100% CPU spin.
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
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
                    DaemonEvent::PtyOutput { split_id, pty_id, bytes } => {
                        state.handle_pty_output(&split_id, pty_id, &bytes);
                        should_flush = true;
                    }
                    DaemonEvent::PtyExited { split_id, pty_id } => {
                        state.handle_pty_exited(&split_id, pty_id).await;
                        if state.shutdown_requested {
                            info!("last window closed; shutting down daemon");
                            break;
                        }
                        should_flush = true;
                    }
                    DaemonEvent::InspectionResult { split_id, pty_id, inspection } => {
                        should_flush = state
                            .apply_inspection_result(&split_id, pty_id, inspection)
                            .await;
                    }
                    DaemonEvent::ConfigReloaded => {
                        debug!("reloading config after file change");
                        let _ = state.reload_config().await;
                        if let Some(secs) = state.pending_archive_secs.take() {
                            archive_period = Duration::from_secs(secs);
                            next_archive = tokio::time::Instant::now() + archive_period;
                        }
                        should_flush = true;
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
            _ = sighup.recv() => {
                debug!("ignoring SIGHUP in daemon");
            }
            _ = sigterm.recv() => {
                info!("received SIGTERM; checkpointing and shutting down");
                break;
            }
            _ = sigint.recv() => {
                info!("received SIGINT; checkpointing and shutting down");
                break;
            }
        }
    }

    drop(listener);
    // Give writer tasks a brief window to flush queued `ServerMsg::Detached` / `ActionAck` frames.
    tokio::time::sleep(Duration::from_millis(15)).await;
    state.checkpoint_all_scrollbacks();
    state.sighup_all_ptys();
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_file(&pid_file);
    let _ = std::fs::remove_file(&lock_file);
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

fn start_config_watcher(
    cfg_path: &Path,
    event_tx: mpsc::Sender<DaemonEvent>,
) -> Option<RecommendedWatcher> {
    let watch_dir = cfg_path.parent()?.to_path_buf();
    if !watch_dir.as_os_str().is_empty() {
        let _ = std::fs::create_dir_all(&watch_dir);
    }
    let target_name = cfg_path.file_name()?.to_os_string();

    // If `cfg_path` is a symlink (e.g. dotfiles repo), also watch its canonicalized target.
    let mut watched_names = vec![target_name];
    let mut extra_watch_dir: Option<PathBuf> = None;
    if let Ok(meta) = std::fs::symlink_metadata(cfg_path) {
        if meta.file_type().is_symlink() {
            if let Ok(canon) = std::fs::canonicalize(cfg_path) {
                if let (Some(cdir), Some(cname)) = (canon.parent(), canon.file_name()) {
                    if cdir != watch_dir {
                        extra_watch_dir = Some(cdir.to_path_buf());
                    }
                    if !watched_names.iter().any(|n| n == cname) {
                        watched_names.push(cname.to_os_string());
                    }
                }
            }
        }
    }

    // Debounce filesystem notifications (150ms) so non-atomic truncate+write sequences
    // do not trigger mid-write reloads, and use async `send` so reloads are never dropped.
    let notify_signal = Arc::new(Notify::new());
    let debouncer_signal = Arc::clone(&notify_signal);
    tokio::spawn(async move {
        loop {
            debouncer_signal.notified().await;
            loop {
                tokio::select! {
                    _ = debouncer_signal.notified() => {
                        // Coalesce burst of events while editor is writing/renaming.
                    }
                    _ = tokio::time::sleep(Duration::from_millis(150)) => {
                        break;
                    }
                }
            }
            if event_tx.send(DaemonEvent::ConfigReloaded).await.is_err() {
                break;
            }
        }
    });

    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(event) = res {
            let relevant_kind = matches!(
                event.kind,
                EventKind::Create(_)
                    | EventKind::Modify(_)
                    | EventKind::Remove(_)
                    | EventKind::Any
            );
            let touches_config = event.paths.iter().any(|p| {
                p.file_name()
                    .is_some_and(|name| watched_names.iter().any(|w| w.as_os_str() == name))
            });
            if relevant_kind && touches_config {
                notify_signal.notify_one();
            }
        }
    })
    .map_err(|err| warn!("failed to create config watcher: {err}"))
    .ok()?;

    if let Err(err) = watcher.watch(&watch_dir, RecursiveMode::NonRecursive) {
        warn!(
            "failed to watch config directory {}: {err}",
            watch_dir.display()
        );
        return None;
    }
    if let Some(ref extra_dir) = extra_watch_dir {
        if let Err(err) = watcher.watch(extra_dir, RecursiveMode::NonRecursive) {
            warn!(
                "failed to watch symlink target config directory {}: {err}",
                extra_dir.display()
            );
        }
    }
    Some(watcher)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_daemon_lock_rejects_second_holder_and_sets_cloexec() {
        let dir = std::env::temp_dir().join(format!(
            "termul-lock-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join("termul.lock");

        let fd1 = acquire_daemon_lock(&lock).expect("first lock should succeed");
        let flags = unsafe { libc::fcntl(fd1.0.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0 && (flags & libc::FD_CLOEXEC) != 0);

        let err = acquire_daemon_lock(&lock).expect_err("second lock must fail");
        assert!(err.to_string().contains("already running"));

        drop(fd1);
        let fd2 = acquire_daemon_lock(&lock).expect("lock should succeed after drop");
        drop(fd2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
