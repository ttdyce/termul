mod manpage;
mod setup_keys;

use anyhow::Result;
use clap::{Args, Parser, Subcommand, ValueEnum};
use setup_keys::{run_setup_keys, TerminalKind};
use termul_client::overlays::format_key_bindings_plain;
use termul_client::{
    kill_server, query_status, run_client, send_action, send_action_if_running, KillServerOutcome,
};
use termul_core::{config_path, Axis, Config, Direction, LayoutPreset, TabBarPosition, TabId};
use termul_proto::CommandAction;

#[derive(Debug, Parser)]
#[command(
    name = "termul",
    version,
    about = "Local-first Unix terminal multiplexer with browser-grade tabs, BSP splits, and zero-setup SSH context"
)]
struct Cli {
    /// Allow launching an interactive termul client inside an existing termul session
    #[arg(long, global = true)]
    allow_nested: bool,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Attach to an existing Window (or the default Window if omitted)
    #[command(alias = "a")]
    Attach {
        /// Window name to attach to (fails if named window does not exist)
        window: Option<String>,
    },
    /// Create or attach to a named Window
    New {
        /// Window name
        window: Option<String>,
    },
    /// Run the background Unix-socket daemon in the foreground
    Daemon,
    /// List windows, active tabs, favorites, and archived tabs
    Ls,
    /// Stop the running daemon cleanly (checkpointing state to SQLite)
    KillServer,
    /// Print or apply terminal key-passthrough configuration for Cmd shortcuts
    SetupKeys {
        #[arg(value_enum)]
        terminal: TerminalKind,
        /// Apply bindings to the terminal's config file where supported (creates the file if missing)
        #[arg(long)]
        apply: bool,
    },
    /// Manage tabs in the active window
    Tab(TabArgs),
    /// Manage windows (create, list, switch, rename, delete)
    #[command(alias = "win")]
    Window(WindowArgs),
    /// Split the focused pane
    Split(SplitArgs),
    /// Focus an adjacent split or the last-used split (for vim-tmux-navigator integration)
    Focus {
        #[arg(value_enum)]
        target: FocusTargetArg,
    },
    /// Apply or cycle split layout presets
    Layout {
        #[arg(value_enum)]
        preset: LayoutArg,
    },
    /// Move panes between tabs (join, send, break)
    Pane(PaneArgs),
    /// Archive the active tab
    Archive,
    /// Manage saved favorite blueprints
    #[command(alias = "fav")]
    Favorite(FavoriteArgs),
    /// Launch a new tab connected to an SSH host alias
    Ssh { alias: String },
    /// Reload ~/.config/termul/config.toml on the running daemon
    ReloadConfig,
    /// Move the status/tab bar to top, bottom, left, or right
    #[command(alias = "bar")]
    StatusBar {
        /// Status bar placement
        #[arg(value_enum)]
        position: StatusBarPosArg,
    },
    /// Show key bindings (keyboard shortcuts)
    #[command(aliases = ["shortcuts", "keybindings"])]
    Keys,
    /// Print the Unix man page (roff) to stdout
    Man,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum StatusBarPosArg {
    Top,
    Bottom,
    Left,
    Right,
}

impl From<StatusBarPosArg> for TabBarPosition {
    fn from(pos: StatusBarPosArg) -> Self {
        match pos {
            StatusBarPosArg::Top => TabBarPosition::Top,
            StatusBarPosArg::Bottom => TabBarPosition::Bottom,
            StatusBarPosArg::Left => TabBarPosition::Left,
            StatusBarPosArg::Right => TabBarPosition::Right,
        }
    }
}

#[derive(Debug, Args)]
struct TabArgs {
    #[command(subcommand)]
    cmd: TabCmd,
}

#[derive(Debug, Subcommand)]
enum TabCmd {
    /// Create a new tab
    New {
        #[arg(long)]
        title: Option<String>,
        /// Command and arguments to execute in the new tab (accepts multiple args and flags)
        #[arg(long, num_args = 1.., allow_hyphen_values = true)]
        cmd: Option<Vec<String>>,
    },
    /// Pin all active tabs in the current window
    PinAll,
    /// Move the active tab to another window (creating it if it doesn't exist)
    Move {
        /// Destination window name or ID
        window: String,
        /// Switch the client to the destination window after moving
        #[arg(long)]
        follow: bool,
    },
}

#[derive(Debug, Args)]
struct WindowArgs {
    #[command(subcommand)]
    cmd: WindowCmd,
}

#[derive(Debug, Subcommand)]
enum WindowCmd {
    /// List all windows
    #[command(alias = "ls")]
    List,
    /// Create a new window
    New {
        /// Window name
        name: String,
        /// Attach interactively to the newly created window
        #[arg(long)]
        attach: bool,
    },
    /// Switch to an existing window
    Switch {
        /// Window name
        name: String,
        /// Attach interactively to the window instead of switching existing clients
        #[arg(long)]
        attach: bool,
    },
    /// Rename a window: `termul window rename <new>` or `termul window rename <old> <new>`
    Rename {
        /// Target window name (alternative to passing <old> <new>)
        #[arg(long)]
        window: Option<String>,
        /// New window name (or existing window name if a second positional argument is given)
        first: String,
        /// New window name when specifying both <old> and <new>
        second: Option<String>,
    },
    /// Delete a window and close its tabs
    #[command(alias = "rm")]
    Delete {
        /// Window name to delete (defaults to active window)
        window: Option<String>,
        /// Force deletion even if the window has pinned tabs
        #[arg(long)]
        force: bool,
    },
    /// Switch to the last used window
    Last,
}

#[derive(Debug, Args)]
struct SplitArgs {
    /// Split horizontally (side-by-side, default)
    #[arg(long, conflicts_with = "vertical")]
    horizontal: bool,
    /// Split vertically (top/bottom)
    #[arg(long)]
    vertical: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum FocusTargetArg {
    Left,
    Down,
    Up,
    Right,
    #[value(alias = "prev")]
    Last,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum LayoutArg {
    Next,
    #[value(name = "even-h", alias = "even-horizontal")]
    EvenHorizontal,
    #[value(name = "even-v", alias = "even-vertical")]
    EvenVertical,
    #[value(name = "main-h", alias = "main-horizontal")]
    MainHorizontal,
    #[value(name = "main-v", alias = "main-vertical")]
    MainVertical,
    Tiled,
}

#[derive(Debug, Args)]
struct PaneArgs {
    #[command(subcommand)]
    cmd: PaneCmd,
}

#[derive(Debug, Subcommand)]
enum PaneCmd {
    /// Pull the focused pane from another tab into the active tab
    Join {
        /// Source tab (1-based index, tab ID, or title)
        tab: String,
        /// Split horizontally (side-by-side, default)
        #[arg(long, conflicts_with = "vertical")]
        horizontal: bool,
        /// Split vertically (top/bottom)
        #[arg(long)]
        vertical: bool,
    },
    /// Send the active pane into another tab
    Send {
        /// Destination tab (1-based index, tab ID, or title)
        tab: String,
        /// Split horizontally (side-by-side, default)
        #[arg(long, conflicts_with = "vertical")]
        horizontal: bool,
        /// Split vertically (top/bottom)
        #[arg(long)]
        vertical: bool,
    },
    /// Break the focused pane out into a new tab
    Break,
    /// Toggle synchronized typing across all panes in the active tab
    #[command(alias = "sync-typing")]
    Sync,
}

#[derive(Debug, Args)]
struct FavoriteArgs {
    #[command(subcommand)]
    cmd: FavoriteCmd,
}

#[derive(Debug, Subcommand)]
enum FavoriteCmd {
    /// List saved favorite blueprints
    #[command(alias = "ls")]
    List,
    /// Save the active tab layout as a favorite blueprint
    #[command(aliases = ["new", "create"])]
    Save { name: String },
    /// Spawn a saved favorite blueprint by name
    Spawn { name: String },
    /// Rename a saved favorite blueprint
    Rename { old_name: String, new_name: String },
    /// Delete a saved favorite blueprint
    #[command(alias = "rm")]
    Delete { name: String },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    // Pure-sync commands exit immediately without constructing a Tokio runtime.
    match cli.command {
        Some(Commands::SetupKeys { terminal, apply }) => return run_setup_keys(terminal, apply),
        Some(Commands::Keys) => {
            let cfg = Config::load_from_path(&config_path());
            print!("{}", format_key_bindings_plain(&cfg));
            return Ok(());
        }
        Some(Commands::Man) => {
            print!("{}", manpage::render_man_page());
            return Ok(());
        }
        _ => {}
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(2)
        .thread_keep_alive(std::time::Duration::from_secs(10))
        .build()?;
    rt.block_on(async_main(cli))
}

async fn async_main(cli: Cli) -> Result<()> {
    if matches!(cli.command, Some(Commands::Daemon)) {
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
            )
            .init();
        return termul_server::run_daemon().await;
    }

    match cli.command {
        None => {
            check_nested_session(cli.allow_nested)?;
            run_client(None, true).await
        }
        Some(Commands::Attach { window }) => {
            check_nested_session(cli.allow_nested)?;
            // `termul attach` with no name attaches to default (creating if daemon just booted);
            // `termul attach <name>` requires the named window to already exist.
            let create_if_missing = window.is_none();
            run_client(window, create_if_missing).await
        }
        Some(Commands::New { window }) => {
            check_nested_session(cli.allow_nested)?;
            run_client(window, true).await
        }
        Some(Commands::Daemon) => unreachable!(),
        Some(Commands::Ls) => {
            let Some(snap) = query_status().await? else {
                println!("No termul server running.");
                return Ok(());
            };
            println!("Windows:");
            for w in &snap.windows {
                println!(
                    "  {} {} ({} active tab(s))",
                    if w.is_current { "*" } else { " " },
                    w.name,
                    w.tab_count
                );
            }
            println!("\nActive Tabs in '{}':", snap.window_name);
            for t in &snap.tabs {
                println!(
                    "  {} {}{} [{} split(s)]",
                    if t.is_active { ">" } else { " " },
                    if t.pinned { "[pinned] " } else { "" },
                    t.title,
                    t.split_count
                );
            }
            println!("\nArchived Tabs: {}", snap.archive_count);
            for a in &snap.archived_tabs {
                println!("  {} {} ({})", a.status_label, a.title, a.window_name);
            }
            println!("\nFavorites: {}", snap.favorites.len());
            for f in &snap.favorites {
                println!("  ★ {} ({} split(s))", f.name, f.split_count);
            }
            Ok(())
        }
        Some(Commands::KillServer) => {
            match kill_server().await? {
                KillServerOutcome::Stopped => println!("Stopped termul server."),
                KillServerOutcome::ForceKilled(pid) => {
                    println!("Force-killed termul server (pid {pid}).");
                }
                KillServerOutcome::CleanedStaleSocket => {
                    println!("Cleaned up stale termul socket.");
                }
                KillServerOutcome::NotRunning => println!("No termul server running."),
            }
            Ok(())
        }
        Some(Commands::SetupKeys { .. } | Commands::Keys | Commands::Man) => unreachable!(),
        Some(Commands::Tab(TabArgs { cmd })) => match cmd {
            TabCmd::New { title, cmd } => {
                send_action(CommandAction::NewTab { title, cmd }).await
            }
            TabCmd::PinAll => send_action(CommandAction::PinAllTabs).await,
            TabCmd::Move { window, follow } => {
                send_action(CommandAction::MoveTabToWindow {
                    tab_id: None,
                    target_window: window,
                    follow,
                })
                .await
            }
        },
        Some(Commands::Window(WindowArgs { cmd })) => match cmd {
            WindowCmd::List => {
                let Some(snap) = query_status().await? else {
                    println!("No termul server running.");
                    return Ok(());
                };
                for w in &snap.windows {
                    println!(
                        "{} {} ({} active tab(s))",
                        if w.is_current { "*" } else { " " },
                        w.name,
                        w.tab_count
                    );
                }
                Ok(())
            }
            WindowCmd::New { name, attach } => {
                send_action(CommandAction::CreateWindow { name: name.clone() }).await?;
                if attach {
                    check_nested_session(cli.allow_nested)?;
                    run_client(Some(name), false).await?;
                }
                Ok(())
            }
            WindowCmd::Switch { name, attach } => {
                if attach {
                    check_nested_session(cli.allow_nested)?;
                    run_client(Some(name), false).await
                } else {
                    send_action(CommandAction::SwitchWindow(name)).await
                }
            }
            WindowCmd::Rename {
                window,
                first,
                second,
            } => {
                let (target_win, new_name) = match (window, second) {
                    (Some(_), Some(_)) => {
                        anyhow::bail!("cannot combine --window with both <old> and <new>")
                    }
                    (Some(w), None) => (Some(w), first),
                    (None, Some(new_name)) => (Some(first), new_name),
                    (None, None) => (None, first),
                };
                send_action(CommandAction::RenameWindow {
                    window: target_win,
                    new_name,
                })
                .await
            }
            WindowCmd::Delete { window, force } => {
                send_action(CommandAction::DeleteWindow { window, force }).await
            }
            WindowCmd::Last => send_action(CommandAction::SwitchLastWindow).await,
        },
        Some(Commands::Split(args)) => {
            let axis = if args.vertical {
                Axis::Vertical
            } else {
                let _ = args.horizontal;
                Axis::Horizontal
            };
            send_action(CommandAction::Split(axis)).await
        }
        Some(Commands::Focus { target }) => {
            let action = match target {
                FocusTargetArg::Left => CommandAction::FocusDirection(Direction::Left),
                FocusTargetArg::Down => CommandAction::FocusDirection(Direction::Down),
                FocusTargetArg::Up => CommandAction::FocusDirection(Direction::Up),
                FocusTargetArg::Right => CommandAction::FocusDirection(Direction::Right),
                FocusTargetArg::Last => CommandAction::FocusLastSplit,
            };
            send_action(action).await
        }
        Some(Commands::Layout { preset }) => {
            let action = match preset {
                LayoutArg::Next => CommandAction::NextLayout,
                LayoutArg::EvenHorizontal => {
                    CommandAction::ApplyLayout(LayoutPreset::EvenHorizontal)
                }
                LayoutArg::EvenVertical => CommandAction::ApplyLayout(LayoutPreset::EvenVertical),
                LayoutArg::MainHorizontal => {
                    CommandAction::ApplyLayout(LayoutPreset::MainHorizontal)
                }
                LayoutArg::MainVertical => CommandAction::ApplyLayout(LayoutPreset::MainVertical),
                LayoutArg::Tiled => CommandAction::ApplyLayout(LayoutPreset::Tiled),
            };
            send_action(action).await
        }
        Some(Commands::Pane(PaneArgs { cmd })) => match cmd {
            PaneCmd::Join {
                tab,
                horizontal,
                vertical,
            } => {
                let _ = horizontal;
                let axis = if vertical {
                    Axis::Vertical
                } else {
                    Axis::Horizontal
                };
                let source_tab = resolve_other_tab_id(&tab).await?;
                send_action(CommandAction::JoinPane {
                    source_tab,
                    source_split: None,
                    axis,
                })
                .await
            }
            PaneCmd::Send {
                tab,
                horizontal,
                vertical,
            } => {
                let _ = horizontal;
                let axis = if vertical {
                    Axis::Vertical
                } else {
                    Axis::Horizontal
                };
                let target_tab = resolve_other_tab_id(&tab).await?;
                send_action(CommandAction::SendPane { target_tab, axis }).await
            }
            PaneCmd::Break => send_action(CommandAction::BreakPane).await,
            PaneCmd::Sync => send_action(CommandAction::ToggleSyncTyping).await,
        },
        Some(Commands::Archive) => send_action(CommandAction::ArchiveTab(None)).await,
        Some(Commands::Favorite(FavoriteArgs { cmd })) => match cmd {
            FavoriteCmd::List => {
                let Some(snap) = query_status().await? else {
                    println!("No termul server running.");
                    return Ok(());
                };
                for f in &snap.favorites {
                    println!("★ {} ({} split(s))", f.name, f.split_count);
                }
                Ok(())
            }
            FavoriteCmd::Save { name } => {
                send_action(CommandAction::SaveFavorite { tab_id: None, name }).await
            }
            FavoriteCmd::Spawn { name } => {
                let id = resolve_favorite_id(&name).await?;
                send_action(CommandAction::SpawnFavorite(id)).await
            }
            FavoriteCmd::Rename { old_name, new_name } => {
                let favorite_id = resolve_favorite_id(&old_name).await?;
                send_action(CommandAction::RenameFavorite {
                    favorite_id,
                    new_name,
                })
                .await
            }
            FavoriteCmd::Delete { name } => {
                let id = resolve_favorite_id(&name).await?;
                send_action(CommandAction::DeleteFavorite(id)).await
            }
        },
        Some(Commands::Ssh { alias }) => send_action(CommandAction::LaunchSsh { alias }).await,
        Some(Commands::ReloadConfig) => {
            if !send_action_if_running(CommandAction::ReloadConfig).await? {
                println!("No termul server running.");
            }
            Ok(())
        }
        Some(Commands::StatusBar { position }) => {
            send_action(CommandAction::SetTabBarPosition(position.into())).await
        }
    }
}

async fn resolve_favorite_id(name: &str) -> Result<termul_core::FavoriteId> {
    let Some(snap) = query_status().await? else {
        anyhow::bail!("no termul server running");
    };
    snap.favorites
        .iter()
        .find(|f| f.name == name)
        .map(|f| f.id.clone())
        .ok_or_else(|| anyhow::anyhow!("favorite '{name}' not found"))
}

async fn resolve_other_tab_id(spec: &str) -> Result<TabId> {
    let Some(snap) = query_status().await? else {
        anyhow::bail!("no termul server running");
    };
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        anyhow::bail!("tab target cannot be empty");
    }
    // 1. Exact TabId
    if let Some(t) = snap
        .tabs
        .iter()
        .find(|t| t.id.as_str() == trimmed && t.id != snap.active_tab)
    {
        return Ok(t.id.clone());
    }
    // 2. 1-based index
    if let Ok(idx) = trimmed.parse::<usize>() {
        if idx >= 1 {
            if let Some(t) = snap.tabs.get(idx - 1) {
                if t.id == snap.active_tab {
                    anyhow::bail!("tab {idx} is already the active tab");
                }
                return Ok(t.id.clone());
            }
        }
    }
    // 3. Exact or substring title match (excluding active tab)
    let lower = trimmed.to_ascii_lowercase();
    if let Some(t) = snap
        .tabs
        .iter()
        .find(|t| t.id != snap.active_tab && t.title.eq_ignore_ascii_case(trimmed))
    {
        return Ok(t.id.clone());
    }
    if let Some(t) = snap
        .tabs
        .iter()
        .find(|t| t.id != snap.active_tab && t.title.to_ascii_lowercase().contains(&lower))
    {
        return Ok(t.id.clone());
    }
    anyhow::bail!("no other active tab matching '{trimmed}'")
}

fn is_truthy_env(val: Option<&std::ffi::OsStr>) -> bool {
    let Some(v) = val else {
        return false;
    };
    let s = v.to_string_lossy();
    let trimmed = s.trim();
    !trimmed.is_empty()
        && trimmed != "0"
        && !trimmed.eq_ignore_ascii_case("false")
        && !trimmed.eq_ignore_ascii_case("no")
}

fn check_nested_from_env(
    termul_env: Option<&std::ffi::OsStr>,
    allow_env: Option<&std::ffi::OsStr>,
    allow_flag: bool,
) -> Result<()> {
    let in_termul = termul_env.is_some_and(|v| {
        let s = v.to_string_lossy();
        let trimmed = s.trim();
        !trimmed.is_empty() && trimmed != "0"
    });
    if in_termul && !allow_flag && !is_truthy_env(allow_env) {
        anyhow::bail!(
            "Refusing to start a nested termul session inside termul (TERMUL is set). Pass --allow-nested (or set TERMUL_ALLOW_NESTED=1) to override, or use subcommands like 'termul tab new' / 'termul window new'."
        );
    }
    Ok(())
}

fn check_nested_session(allow_nested: bool) -> Result<()> {
    check_nested_from_env(
        std::env::var_os("TERMUL").as_deref(),
        std::env::var_os("TERMUL_ALLOW_NESTED").as_deref(),
        allow_nested,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_tab_new_cmd_accepts_multi_args_and_flags() {
        let cli = Cli::try_parse_from([
            "termul",
            "tab",
            "new",
            "--title",
            "db",
            "--cmd",
            "ssh",
            "-p",
            "2222",
            "prod-db",
        ])
        .expect("should parse multi-arg --cmd with flags");

        match cli.command {
            Some(Commands::Tab(TabArgs {
                cmd: TabCmd::New { title, cmd },
            })) => {
                assert_eq!(title.as_deref(), Some("db"));
                assert_eq!(
                    cmd,
                    Some(vec![
                        "ssh".to_string(),
                        "-p".to_string(),
                        "2222".to_string(),
                        "prod-db".to_string()
                    ])
                );
            }
            other => panic!("unexpected parsed command: {other:?}"),
        }
    }

    #[test]
    fn nested_termul_blocked_unless_explicitly_allowed() {
        use std::ffi::OsStr;

        assert!(check_nested_from_env(None, None, false).is_ok());
        assert!(check_nested_from_env(Some(OsStr::new("")), None, false).is_ok());
        assert!(check_nested_from_env(Some(OsStr::new("0")), None, false).is_ok());

        let err = check_nested_from_env(Some(OsStr::new("1")), None, false)
            .expect_err("TERMUL=1 without override should fail");
        assert!(err.to_string().contains("--allow-nested"));
        assert!(err.to_string().contains("TERMUL_ALLOW_NESTED=1"));

        assert!(check_nested_from_env(Some(OsStr::new("1")), None, true).is_ok());
        assert!(
            check_nested_from_env(Some(OsStr::new("1")), Some(OsStr::new("1")), false).is_ok()
        );
        assert!(
            check_nested_from_env(Some(OsStr::new("1")), Some(OsStr::new("0")), false).is_err()
        );
    }

    #[test]
    fn cli_allow_nested_flag_parses_globally() {
        let cli = Cli::try_parse_from(["termul", "--allow-nested"]).unwrap();
        assert!(cli.allow_nested);
        let attach = Cli::try_parse_from(["termul", "attach", "--allow-nested", "work"]).unwrap();
        assert!(attach.allow_nested);
    }

    #[test]
    fn cli_a_alias_parses_as_attach() {
        let bare = Cli::try_parse_from(["termul", "a"]).unwrap();
        assert!(matches!(bare.command, Some(Commands::Attach { window: None })));

        let named = Cli::try_parse_from(["termul", "a", "work"]).unwrap();
        assert!(matches!(
            named.command,
            Some(Commands::Attach { window: Some(ref w) }) if w == "work"
        ));
    }

    #[test]
    fn cli_favorite_crud_pin_all_and_window_last_parse() {
        let pin_all = Cli::try_parse_from(["termul", "tab", "pin-all"]).unwrap();
        assert!(matches!(
            pin_all.command,
            Some(Commands::Tab(TabArgs {
                cmd: TabCmd::PinAll
            }))
        ));

        let win_last = Cli::try_parse_from(["termul", "win", "last"]).unwrap();
        assert!(matches!(
            win_last.command,
            Some(Commands::Window(WindowArgs {
                cmd: WindowCmd::Last
            }))
        ));

        let fav_save = Cli::try_parse_from(["termul", "fav", "save", "api"]).unwrap();
        assert!(matches!(
            fav_save.command,
            Some(Commands::Favorite(FavoriteArgs {
                cmd: FavoriteCmd::Save { ref name }
            })) if name == "api"
        ));

        let fav_rename = Cli::try_parse_from(["termul", "fav", "rename", "api", "api2"]).unwrap();
        assert!(matches!(
            fav_rename.command,
            Some(Commands::Favorite(FavoriteArgs {
                cmd: FavoriteCmd::Rename {
                    ref old_name,
                    ref new_name,
                }
            })) if old_name == "api" && new_name == "api2"
        ));

        let fav_rm = Cli::try_parse_from(["termul", "fav", "rm", "api2"]).unwrap();
        assert!(matches!(
            fav_rm.command,
            Some(Commands::Favorite(FavoriteArgs {
                cmd: FavoriteCmd::Delete { ref name }
            })) if name == "api2"
        ));
    }

    #[test]
    fn cli_keys_shortcuts_and_man_parse() {
        let keys = Cli::try_parse_from(["termul", "keys"]).unwrap();
        assert!(matches!(keys.command, Some(Commands::Keys)));

        let shortcuts = Cli::try_parse_from(["termul", "shortcuts"]).unwrap();
        assert!(matches!(shortcuts.command, Some(Commands::Keys)));

        let man = Cli::try_parse_from(["termul", "man"]).unwrap();
        assert!(matches!(man.command, Some(Commands::Man)));
    }

    #[test]
    fn cli_focus_layout_and_pane_parse() {
        let f_left = Cli::try_parse_from(["termul", "focus", "left"]).unwrap();
        assert!(matches!(
            f_left.command,
            Some(Commands::Focus {
                target: FocusTargetArg::Left
            })
        ));
        let f_last = Cli::try_parse_from(["termul", "focus", "prev"]).unwrap();
        assert!(matches!(
            f_last.command,
            Some(Commands::Focus {
                target: FocusTargetArg::Last
            })
        ));

        let l_next = Cli::try_parse_from(["termul", "layout", "next"]).unwrap();
        assert!(matches!(
            l_next.command,
            Some(Commands::Layout {
                preset: LayoutArg::Next
            })
        ));
        let l_tiled = Cli::try_parse_from(["termul", "layout", "tiled"]).unwrap();
        assert!(matches!(
            l_tiled.command,
            Some(Commands::Layout {
                preset: LayoutArg::Tiled
            })
        ));

        let p_join = Cli::try_parse_from(["termul", "pane", "join", "2", "--vertical"]).unwrap();
        assert!(matches!(
            p_join.command,
            Some(Commands::Pane(PaneArgs {
                cmd: PaneCmd::Join {
                    ref tab,
                    horizontal: false,
                    vertical: true
                }
            })) if tab == "2"
        ));
        let p_send = Cli::try_parse_from(["termul", "pane", "send", "logs"]).unwrap();
        assert!(matches!(
            p_send.command,
            Some(Commands::Pane(PaneArgs {
                cmd: PaneCmd::Send {
                    ref tab,
                    horizontal: false,
                    vertical: false
                }
            })) if tab == "logs"
        ));
        let p_break = Cli::try_parse_from(["termul", "pane", "break"]).unwrap();
        assert!(matches!(
            p_break.command,
            Some(Commands::Pane(PaneArgs {
                cmd: PaneCmd::Break
            }))
        ));

        let t_move = Cli::try_parse_from(["termul", "tab", "move", "ops", "--follow"]).unwrap();
        assert!(matches!(
            t_move.command,
            Some(Commands::Tab(TabArgs {
                cmd: TabCmd::Move {
                    ref window,
                    follow: true,
                }
            })) if window == "ops"
        ));
    }
}
