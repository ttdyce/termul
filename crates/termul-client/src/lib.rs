pub mod input;
pub mod overlays;
pub mod renderer;
pub mod terminal;
mod ui_kit;

use crate::input::{InputController, InputOutcome};
use crate::renderer::{HitRegions, Renderer};
use crate::terminal::{
    clear_outer_terminal_title, open_url_in_browser, write_clipboard, write_outer_terminal_title,
    TerminalGuard,
};
use anyhow::{bail, Context, Result};
use crossterm::event::{Event, EventStream};
use futures_util::StreamExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use termul_core::{pid_path, socket_path, Config};
use termul_proto::framing::{read_frame, read_frame_buf, write_frame};
use termul_proto::{ClientMsg, CommandAction, ServerMsg, UiSnapshot, PROTOCOL_VERSION};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::signal::unix::{signal, SignalKind};
use tracing::warn;

/// Connects to the running termul daemon, or auto-spawns one in the background.
pub async fn connect_or_spawn_daemon() -> Result<UnixStream> {
    let sock = socket_path();
    if let Ok(stream) = UnixStream::connect(&sock).await {
        return Ok(stream);
    }

    let exe = std::env::current_exe().context("cannot locate current termul binary")?;
    let mut cmd = Command::new(exe);
    cmd.arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Safety: setsid detaches the daemon into its own session.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("failed to auto-spawn termul daemon")?;

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(stream) = UnixStream::connect(&sock).await {
            // Reap immediately if this child lost a startup bind race and already exited.
            let _ = child.try_wait();
            return Ok(stream);
        }
        if let Ok(Some(status)) = child.try_wait() {
            // Check one last time in case a concurrently spawned daemon bound the socket.
            if let Ok(stream) = UnixStream::connect(&sock).await {
                return Ok(stream);
            }
            bail!(
                "termul daemon exited prematurely ({status}) before creating socket at {}",
                sock.display()
            );
        }
        if Instant::now() >= deadline {
            let _ = child.try_wait();
            bail!(
                "timed out waiting for termul daemon socket at {}",
                sock.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Sends a one-shot message to the daemon without registering an interactive/resizeable session.
/// Read-only queries (`QueryStatus`) and `Shutdown` do not auto-spawn a daemon if none is running.
pub async fn send_oneshot(msg: ClientMsg, expect_reply: bool) -> Result<Option<ServerMsg>> {
    let should_spawn = !matches!(msg, ClientMsg::Shutdown | ClientMsg::QueryStatus);
    let stream = if should_spawn {
        connect_or_spawn_daemon().await?
    } else {
        let sock = socket_path();
        match UnixStream::connect(&sock).await {
            Ok(s) => s,
            Err(_) => return Ok(None),
        }
    };

    let (mut reader, mut writer) = stream.into_split();
    write_frame(&mut writer, &msg).await?;
    let _ = writer.shutdown().await;
    if expect_reply {
        let reply = read_frame::<_, ServerMsg>(&mut reader).await?;
        if let Some(ServerMsg::VersionMismatch {
            server_version,
            client_version,
        }) = reply
        {
            bail!(
                "protocol version mismatch: client v{client_version}, server v{server_version} (restart daemon with `termul kill-server`)"
            );
        }
        Ok(reply)
    } else {
        let _ = tokio::time::timeout(
            Duration::from_millis(100),
            read_frame::<_, ServerMsg>(&mut reader),
        )
        .await;
        Ok(None)
    }
}

/// Queries status from an already-running daemon without auto-spawning one.
pub async fn query_status() -> Result<Option<UiSnapshot>> {
    let sock = socket_path();
    let stream = match UnixStream::connect(&sock).await {
        Ok(s) => s,
        Err(_) => return Ok(None),
    };
    let (mut reader, mut writer) = stream.into_split();
    write_frame(&mut writer, &ClientMsg::QueryStatus).await?;
    let _ = writer.shutdown().await;
    match read_frame::<_, ServerMsg>(&mut reader).await? {
        Some(ServerMsg::StatusDump(snap)) => Ok(Some(*snap)),
        Some(ServerMsg::VersionMismatch {
            server_version,
            client_version,
        }) => bail!(
            "protocol version mismatch: client v{client_version}, server v{server_version}"
        ),
        Some(ServerMsg::ActionAck { ok: false, error }) => {
            bail!("{}", error.unwrap_or_else(|| "daemon rejected query".into()))
        }
        Some(other) => bail!("unexpected reply from termul daemon: {other:?}"),
        None => bail!("termul daemon closed connection before replying to status query"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillServerOutcome {
    Stopped,
    ForceKilled(i32),
    CleanedStaleSocket,
    NotRunning,
}

fn is_pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Verifies that `pid` refers to a `termul` process (guarding against PID reuse before signaling).
fn is_termul_process(pid: i32) -> bool {
    if pid <= 1 || pid == std::process::id() as i32 {
        return false;
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) {
            let first_arg = cmdline.split(|&b| b == 0).next().unwrap_or(&[]);
            let arg0 = String::from_utf8_lossy(first_arg);
            if arg0.rsplit('/').next().is_some_and(|n| n.contains("termul")) {
                return true;
            }
        }
        if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
            if comm.trim().contains("termul") {
                return true;
            }
        }
        false
    }

    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn proc_pidpath(pid: libc::c_int, buffer: *mut libc::c_void, buffersize: u32) -> libc::c_int;
        }
        let mut buf = [0u8; 4096];
        let rc = unsafe {
            proc_pidpath(
                pid as libc::c_int,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len() as u32,
            )
        };
        if rc > 0 {
            let path = String::from_utf8_lossy(&buf[..rc as usize]);
            if path.rsplit('/').next().is_some_and(|n| n.contains("termul")) {
                return true;
            }
        }
        false
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        false
    }
}

/// Gracefully stops the running daemon via IPC, falling back to SIGTERM/SIGKILL
/// (only if the PID is confirmed to be a `termul` process) and cleaning up stale socket/PID files.
pub async fn kill_server() -> Result<KillServerOutcome> {
    let sock = socket_path();
    let pid_file = pid_path();
    let pid = std::fs::read_to_string(&pid_file)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .filter(|&p| p > 1);

    if let Ok(stream) = UnixStream::connect(&sock).await {
        let (_reader, mut writer) = stream.into_split();
        let _ = write_frame(&mut writer, &ClientMsg::Shutdown).await;
        let _ = writer.shutdown().await;

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let files_gone = !sock.exists() && !pid_file.exists();
            let sock_closed = !sock.exists() || UnixStream::connect(&sock).await.is_err();
            let pid_gone = pid.is_none_or(|p| !is_pid_alive(p));
            if files_gone || (sock_closed && pid_gone) {
                let _ = std::fs::remove_file(&sock);
                let _ = std::fs::remove_file(&pid_file);
                return Ok(KillServerOutcome::Stopped);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    if let Some(p) = pid.filter(|&p| is_pid_alive(p) && is_termul_process(p)) {
        unsafe {
            libc::kill(p, libc::SIGTERM);
        }
        let term_deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < term_deadline && is_pid_alive(p) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        if is_pid_alive(p) && is_termul_process(p) {
            unsafe {
                libc::kill(p, libc::SIGKILL);
            }
            let kill_deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < kill_deadline && is_pid_alive(p) {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_file(&pid_file);
        return Ok(KillServerOutcome::ForceKilled(p));
    }

    if sock.exists() || pid_file.exists() {
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_file(&pid_file);
        return Ok(KillServerOutcome::CleanedStaleSocket);
    }

    Ok(KillServerOutcome::NotRunning)
}

/// Runs the interactive TUI client attached to `window` (or the default window).
/// When `create_if_missing` is `false` and a named `window` does not exist, the daemon
/// rejects the attach and an error is returned after restoring the terminal.
pub async fn run_client(window: Option<String>, create_if_missing: bool) -> Result<()> {
    let stream = connect_or_spawn_daemon().await?;
    let (mut reader, mut writer) = stream.into_split();

    let (mut cols, mut rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let _guard = TerminalGuard::enter()?;

    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sighup = signal(SignalKind::hangup())?;
    let mut sigquit = signal(SignalKind::quit())?;

    write_frame(
        &mut writer,
        &ClientMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
            cols,
            rows,
            window,
            create_if_missing,
        },
    )
    .await?;

    let mut events = EventStream::new();
    let (server_tx, mut server_rx) = tokio::sync::mpsc::channel(512);
    let reader_task = tokio::spawn(async move {
        let mut rbuf = Vec::new();
        loop {
            match read_frame_buf::<_, ServerMsg>(&mut reader, &mut rbuf).await {
                Ok(Some(msg)) => {
                    if server_tx.send(Ok(msg)).await.is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    let _ = server_tx.send(Err(err)).await;
                    break;
                }
            }
        }
    });

    let mut renderer = Renderer::new(cols, rows);
    let mut input = InputController::default();
    let mut config = Config::default();
    let mut snapshot: Option<UiSnapshot> = None;
    let mut hits = HitRegions::default();
    let mut notification: Option<(String, Instant)> = None;
    let mut last_outer_title: Option<String> = None;
    let mut dirty_render = false;
    let mut next_render_at: Option<tokio::time::Instant> = None;

    let loop_res: Result<()> = loop {
        let timer_deadline = [
            next_render_at,
            notification
                .as_ref()
                .map(|(_, exp)| tokio::time::Instant::from_std(*exp)),
            input
                .next_drag_scroll_at()
                .map(tokio::time::Instant::from_std),
            input
                .next_prefix_repeat_at()
                .map(tokio::time::Instant::from_std),
            input
                .next_quick_switcher_poll_at()
                .map(tokio::time::Instant::from_std),
        ]
        .into_iter()
        .flatten()
        .min();

        tokio::select! {
            _ = async {
                if let Some(deadline) = timer_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                let now_tokio = tokio::time::Instant::now();
                let now_std = Instant::now();
                if let Some((_, expires)) = &notification {
                    if now_std >= *expires {
                        notification = None;
                        dirty_render = true;
                    }
                }
                if input.poll_prefix_repeat_at(now_std) {
                    dirty_render = true;
                }
                let qs_out = input.poll_quick_switcher_hold_release_at(snapshot.as_ref(), now_std);
                if apply_input_outcome(
                    qs_out,
                    &mut writer,
                    &mut dirty_render,
                    &mut notification,
                    false,
                )
                .await?
                {
                    break Ok(());
                }
                let drag_out = input.poll_drag_scroll_at(&renderer.split_grids, now_std);
                if apply_input_outcome(
                    drag_out,
                    &mut writer,
                    &mut dirty_render,
                    &mut notification,
                    false,
                )
                .await?
                {
                    break Ok(());
                }
                if next_render_at.is_some_and(|t| now_tokio >= t) {
                    next_render_at = None;
                }
                if dirty_render && next_render_at.is_none() {
                    let sel = input.mouse.selection_overlay();
                    let drag = input.mouse.tab_drag_overlay();
                    let notice_str = notification.as_ref().map(|(t, _)| t.as_str());
                    hits = renderer.render(
                        cols,
                        rows,
                        &config,
                        snapshot.as_ref(),
                        &input.overlay,
                        input.prefix_active || input.is_repeat_active(),
                        sel.as_ref(),
                        drag.as_ref(),
                        notice_str,
                    )?;
                    if hits.paste_confirm_visible_lines > 0 {
                        input.set_paste_confirm_visible_lines(hits.paste_confirm_visible_lines);
                    }
                    dirty_render = false;
                }
            }
            _ = sigterm.recv() => {
                let _ = write_frame(&mut writer, &ClientMsg::Detach).await;
                break Ok(());
            }
            _ = sighup.recv() => {
                let _ = write_frame(&mut writer, &ClientMsg::Detach).await;
                break Ok(());
            }
            _ = sigquit.recv() => {
                let _ = write_frame(&mut writer, &ClientMsg::Detach).await;
                break Ok(());
            }
            maybe_ev = events.next() => {
                let ev = match maybe_ev {
                    Some(Ok(ev)) => ev,
                    Some(Err(err)) => {
                        warn!("terminal event stream error: {err}");
                        let _ = write_frame(&mut writer, &ClientMsg::Detach).await;
                        break Ok(());
                    }
                    None => {
                        let _ = write_frame(&mut writer, &ClientMsg::Detach).await;
                        break Ok(());
                    }
                };
                match ev {
                    Event::Key(key) => {
                        let outcome = input.handle_key(key, snapshot.as_ref());
                        if apply_input_outcome(
                            outcome,
                            &mut writer,
                            &mut dirty_render,
                            &mut notification,
                            true,
                        )
                        .await?
                        {
                            break Ok(());
                        }
                    }
                    Event::Mouse(mev) => {
                        let outcome = input.handle_mouse(
                            mev,
                            snapshot.as_ref(),
                            &hits,
                            &renderer.split_grids,
                        );
                        if apply_input_outcome(
                            outcome,
                            &mut writer,
                            &mut dirty_render,
                            &mut notification,
                            false,
                        )
                        .await?
                        {
                            break Ok(());
                        }
                    }
                    Event::Paste(text) => {
                        let outcome = input.handle_paste(text, snapshot.as_ref());
                        if apply_input_outcome(
                            outcome,
                            &mut writer,
                            &mut dirty_render,
                            &mut notification,
                            false,
                        )
                        .await?
                        {
                            break Ok(());
                        }
                    }
                    Event::Resize(nc, nr) => {
                        let new_cols = nc.max(1);
                        if new_cols != cols {
                            input.on_terminal_width_changed();
                        }
                        cols = new_cols;
                        rows = nr.max(1);
                        renderer.resize(cols, rows);
                        write_frame(&mut writer, &ClientMsg::Resize { cols, rows }).await?;
                        dirty_render = true;
                    }
                    Event::FocusGained => {}
                    Event::FocusLost => {
                        input.on_focus_lost();
                    }
                }
            }
            maybe_frame = server_rx.recv() => {
                match maybe_frame {
                    Some(Ok(msg)) => match msg {
                        ServerMsg::Welcome { config: cfg, state, .. } => {
                            config = *cfg;
                            input.apply_config(&config);
                            renderer.retain_splits(&state);
                            if let Some(exit_msg) = input.sync_with_snapshot(&state) {
                                write_frame(&mut writer, &exit_msg).await?;
                            }
                            sync_outer_title(&config, Some(&state), &mut last_outer_title);
                            snapshot = Some(*state);
                            dirty_render = true;
                        }
                        ServerMsg::StateDelta(state) => {
                            renderer.retain_splits(&state);
                            if let Some(exit_msg) = input.sync_with_snapshot(&state) {
                                write_frame(&mut writer, &exit_msg).await?;
                            }
                            sync_outer_title(&config, Some(&state), &mut last_outer_title);
                            snapshot = Some(*state);
                            dirty_render = true;
                        }
                        ServerMsg::GridDamage {
                            split_id,
                            cursor,
                            dirty_cells,
                            display_offset,
                            history_size,
                            clear_first,
                        } => {
                            let (sc, sr) = snapshot
                                .as_ref()
                                .and_then(|s| s.splits.iter().find(|sp| sp.id == split_id))
                                .map(|sp| (sp.rect.width, sp.rect.height))
                                .unwrap_or((cols, rows.saturating_sub(1).max(1)));
                            renderer.apply_grid_damage(
                                split_id.clone(),
                                sc,
                                sr,
                                cursor,
                                &dirty_cells,
                                display_offset,
                                history_size,
                                clear_first,
                            );
                            if let Some(exit_msg) =
                                input.on_grid_damage(&split_id, renderer.split_grids.get(&split_id))
                            {
                                write_frame(&mut writer, &exit_msg).await?;
                            }
                            dirty_render = true;
                        }
                        ServerMsg::SearchResults {
                            split_id,
                            matches,
                            error,
                        } => {
                            let grid = renderer.split_grids.get(&split_id);
                            let outcome =
                                input.handle_search_results(split_id, matches, error, grid);
                            if apply_input_outcome(
                                outcome,
                                &mut writer,
                                &mut dirty_render,
                                &mut notification,
                                false,
                            )
                            .await?
                            {
                                break Ok(());
                            }
                        }
                        ServerMsg::GlobalSearchResults { query, hits: gs_hits } => {
                            let outcome = input.handle_global_search_results(query, gs_hits);
                            if apply_input_outcome(
                                outcome,
                                &mut writer,
                                &mut dirty_render,
                                &mut notification,
                                false,
                            )
                            .await?
                            {
                                break Ok(());
                            }
                        }
                        ServerMsg::ExtractedItems { split_id, items } => {
                            let outcome = input.handle_extracted_items(split_id, items);
                            if apply_input_outcome(
                                outcome,
                                &mut writer,
                                &mut dirty_render,
                                &mut notification,
                                false,
                            )
                            .await?
                            {
                                break Ok(());
                            }
                        }
                        ServerMsg::ClipboardText { text } => {
                            let msg = copy_with_notice(&text);
                            notification = Some((msg, Instant::now() + Duration::from_secs(2)));
                            dirty_render = true;
                        }
                        ServerMsg::ConfigUpdated { config: cfg, ssh_hosts } => {
                            config = *cfg;
                            input.apply_config(&config);
                            if let Some(ref mut s) = snapshot {
                                s.ssh_hosts = ssh_hosts;
                            }
                            sync_outer_title(&config, snapshot.as_ref(), &mut last_outer_title);
                            renderer.resize(cols, rows);
                            notification = Some((
                                "Config reloaded".to_string(),
                                Instant::now() + Duration::from_secs(2),
                            ));
                            dirty_render = true;
                        }
                        ServerMsg::Notification { text, .. } => {
                            notification = Some((text, Instant::now() + Duration::from_secs(3)));
                            dirty_render = true;
                        }
                        ServerMsg::VersionMismatch {
                            server_version,
                            client_version,
                        } => {
                            break Err(anyhow::anyhow!(
                                "protocol version mismatch: client v{client_version}, server v{server_version} (restart daemon with `termul kill-server`)"
                            ));
                        }
                        ServerMsg::ActionAck { ok: false, error } => {
                            break Err(anyhow::anyhow!(
                                "{}",
                                error.unwrap_or_else(|| "daemon rejected attach request".into())
                            ));
                        }
                        ServerMsg::ActionAck { ok: true, .. } | ServerMsg::StatusDump(_) => {}
                        ServerMsg::Detached => break Ok(()),
                    },
                    Some(Err(err)) => break Err(err.into()),
                    None => break Ok(()),
                }
            }
        }

        if dirty_render && next_render_at.is_none() {
            next_render_at = Some(tokio::time::Instant::now() + Duration::from_millis(8));
        }
    };

    reader_task.abort();
    loop_res
}

fn copy_with_notice(text: &str) -> String {
    match write_clipboard(text) {
        Ok(res) => {
            let count = text.chars().count();
            match (res.osc52_truncated, res.native_tool) {
                (true, Some(tool)) => {
                    format!("Copied {count} chars ({tool}; OSC 52 capped at 100 KiB)")
                }
                (true, None) => "Copied to clipboard (truncated at 100 KiB)".to_string(),
                (false, Some(tool)) => format!("Copied {count} chars ({tool})"),
                (false, None) => format!("Copied {count} chars to clipboard"),
            }
        }
        Err(err) => format!("Clipboard write failed: {err}"),
    }
}

fn compute_outer_title(snap: &UiSnapshot) -> String {
    let pane_label = snap
        .splits
        .iter()
        .find(|sp| sp.focused)
        .and_then(|sp| sp.pane_title.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            snap.tabs
                .iter()
                .find(|t| t.is_active)
                .map(|t| t.title.clone())
        });
    match pane_label {
        Some(label) if !label.is_empty() => format!("{label} — {} · termul", snap.window_name),
        _ => format!("{} · termul", snap.window_name),
    }
}

fn sync_outer_title(
    config: &Config,
    snap: Option<&UiSnapshot>,
    last_title: &mut Option<String>,
) {
    if !config.set_titles {
        if last_title.take().is_some() {
            let _ = clear_outer_terminal_title();
        }
        return;
    }
    let Some(s) = snap else {
        return;
    };
    let next = compute_outer_title(s);
    if last_title.as_deref() != Some(next.as_str()) && write_outer_terminal_title(&next).is_ok() {
        *last_title = Some(next);
    }
}

async fn apply_input_outcome<W: AsyncWriteExt + Unpin>(
    outcome: InputOutcome,
    writer: &mut W,
    dirty_render: &mut bool,
    notification: &mut Option<(String, Instant)>,
    send_exit_frame: bool,
) -> Result<bool> {
    match outcome {
        InputOutcome::None => Ok(false),
        InputOutcome::Redraw => {
            *dirty_render = true;
            Ok(false)
        }
        InputOutcome::Send(msg) => {
            write_frame(writer, &msg).await?;
            *dirty_render = true;
            Ok(false)
        }
        InputOutcome::SendMany(msgs) => {
            for m in msgs {
                write_frame(writer, &m).await?;
            }
            *dirty_render = true;
            Ok(false)
        }
        InputOutcome::CopyClipboard(text) => {
            let msg = copy_with_notice(&text);
            *notification = Some((msg, Instant::now() + Duration::from_secs(2)));
            *dirty_render = true;
            Ok(false)
        }
        InputOutcome::OpenUrl(url) => {
            let msg = match open_url_in_browser(&url) {
                Ok(()) => format!("Opened {url}"),
                Err(_) => {
                    let _ = write_clipboard(&url);
                    "Copied URL (could not open browser)".to_string()
                }
            };
            *notification = Some((msg, Instant::now() + Duration::from_secs(2)));
            *dirty_render = true;
            Ok(false)
        }
        InputOutcome::Detach => {
            if send_exit_frame {
                let _ = write_frame(writer, &ClientMsg::Detach).await;
            }
            Ok(true)
        }
        InputOutcome::Shutdown => {
            if send_exit_frame {
                let _ = write_frame(writer, &ClientMsg::Shutdown).await;
            }
            Ok(true)
        }
    }
}

/// Dispatches a headless one-shot `CommandAction` without resizing active interactive clients.
pub async fn send_action(action: CommandAction) -> Result<()> {
    let reply = send_oneshot(ClientMsg::OneShot { action }, true).await?;
    match reply {
        Some(ServerMsg::ActionAck { ok: true, .. }) => Ok(()),
        Some(ServerMsg::ActionAck { ok: false, error }) => {
            bail!("{}", error.unwrap_or_else(|| "daemon action failed".into()))
        }
        Some(other) => bail!("unexpected daemon reply: {other:?}"),
        None => bail!("termul daemon closed connection before acknowledging action"),
    }
}

/// Dispatches a headless one-shot `CommandAction` only if a daemon is already running.
/// Returns `Ok(false)` when no daemon is running.
pub async fn send_action_if_running(action: CommandAction) -> Result<bool> {
    let sock = socket_path();
    let stream = match UnixStream::connect(&sock).await {
        Ok(s) => s,
        Err(_) => return Ok(false),
    };
    let (mut reader, mut writer) = stream.into_split();
    write_frame(&mut writer, &ClientMsg::OneShot { action }).await?;
    let _ = writer.shutdown().await;
    match read_frame::<_, ServerMsg>(&mut reader).await? {
        Some(ServerMsg::ActionAck { ok: true, .. }) => Ok(true),
        Some(ServerMsg::ActionAck { ok: false, error }) => {
            bail!("{}", error.unwrap_or_else(|| "daemon action failed".into()))
        }
        Some(ServerMsg::VersionMismatch {
            server_version,
            client_version,
        }) => bail!(
            "protocol version mismatch: client v{client_version}, server v{server_version}"
        ),
        Some(other) => bail!("unexpected daemon reply: {other:?}"),
        None => bail!("termul daemon closed connection before acknowledging action"),
    }
}
