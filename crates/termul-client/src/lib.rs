#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::disallowed_methods, clippy::disallowed_types)
)]

pub mod input;
pub mod overlays;
pub mod renderer;
pub mod setup_keys;
mod ui_kit;

use crate::input::{InputController, InputOutcome};
use crate::overlays::OverlayState;
use crate::renderer::{HitRegions, Renderer};
use anyhow::{bail, Result};
use ccore::external_tools::{open_url_in_browser, write_clipboard};
use ccore::ipc::{
    check_and_cleanup_if_stopped, cleanup_stale_daemon_files, connect_or_spawn_daemon,
    connect_to_daemon, force_stop_daemon_pid, read_daemon_pid, ClientSignals,
};
use ccore::terminal_io::{
    clear_outer_terminal_title, read_terminal_size, write_outer_terminal_title, TerminalGuard,
};
use crossterm::event::{Event, EventStream};
use futures_util::StreamExt;
use std::time::{Duration, Instant};
use termul_core::Config;
use termul_proto::framing::{read_frame, read_frame_buf, write_frame};
use termul_proto::{ClientMsg, CommandAction, ServerMsg, UiSnapshot, PROTOCOL_VERSION};
use tokio::io::AsyncWriteExt;
use tracing::warn;

/// Sends a one-shot message to the daemon without registering an interactive/resizeable session.
/// Read-only queries (`QueryStatus`) and `Shutdown` do not auto-spawn a daemon if none is running.
pub async fn send_oneshot(msg: ClientMsg, expect_reply: bool) -> Result<Option<ServerMsg>> {
    let should_spawn = !matches!(msg, ClientMsg::Shutdown | ClientMsg::QueryStatus);
    let stream = if should_spawn {
        connect_or_spawn_daemon().await?
    } else {
        match connect_to_daemon().await {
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
    let stream = match connect_to_daemon().await {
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

/// Gracefully stops the running daemon via IPC, falling back to `SIGTERM`/`SIGKILL`
/// (only if `ccore::ipc` confirms the PID is a `termul` process) and cleaning stale files.
pub async fn kill_server() -> Result<KillServerOutcome> {
    let pid = read_daemon_pid();

    if let Ok(stream) = connect_to_daemon().await {
        let (_reader, mut writer) = stream.into_split();
        let _ = write_frame(&mut writer, &ClientMsg::Shutdown).await;
        let _ = writer.shutdown().await;

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if check_and_cleanup_if_stopped(pid).await {
                return Ok(KillServerOutcome::Stopped);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    if let Some(p) = pid {
        if force_stop_daemon_pid(p).await {
            return Ok(KillServerOutcome::ForceKilled(p));
        }
    }

    if cleanup_stale_daemon_files() {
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

    let (mut cols, mut rows) = read_terminal_size();
    let _guard = TerminalGuard::enter()?;
    let mut signals = ClientSignals::register()?;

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
    if let Some(check) = setup_keys::check_startup_setup_keys_prompt() {
        input.set_overlay(OverlayState::SetupKeysConfirm {
            terminal: check.terminal,
            config_path: check.config_path,
            missing: check.missing,
            file_exists: check.file_exists,
        });
    }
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
                        &input.split_searches,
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
            _ = signals.next() => {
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
                        ServerMsg::VisibleSplitsSearchResults {
                            query,
                            mode,
                            results,
                            error,
                        } => {
                            let outcome = input.handle_visible_splits_search_results(
                                query,
                                mode,
                                results,
                                error,
                                snapshot.as_ref(),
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
        InputOutcome::ApplySetupKeys { terminal, .. } => {
            let msg = match setup_keys::apply_managed_terminal_config(terminal) {
                Ok(outcome) => setup_keys::format_apply_summary(terminal, &outcome),
                Err(err) => format!("setup-keys failed: {err}"),
            };
            *notification = Some((msg, Instant::now() + Duration::from_secs(4)));
            *dirty_render = true;
            Ok(false)
        }
        InputOutcome::SkipSetupKeysVersion { terminal } => {
            let msg = match setup_keys::dismiss_current_version(terminal) {
                Ok(()) => format!(
                    "Skipped setup-keys prompt for {} until next update",
                    terminal.display_name()
                ),
                Err(err) => format!("Failed to save setup-keys preference: {err}"),
            };
            *notification = Some((msg, Instant::now() + Duration::from_secs(3)));
            *dirty_render = true;
            Ok(false)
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
    let stream = match connect_to_daemon().await {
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
