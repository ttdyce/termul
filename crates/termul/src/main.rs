mod setup_keys;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use setup_keys::{run_setup_keys, TerminalKind};
use termul_client::{
    kill_server, query_status, run_client, send_action, send_action_if_running, KillServerOutcome,
};
use termul_core::Axis;
use termul_proto::CommandAction;

#[derive(Debug, Parser)]
#[command(
    name = "termul",
    version,
    about = "Local-first Unix terminal multiplexer with browser-grade tabs, BSP splits, and zero-setup SSH context"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Attach to an existing Window (or the default Window if omitted)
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
        /// Append bindings directly to the terminal's config file where supported
        #[arg(long)]
        apply: bool,
    },
    /// Manage tabs in the active window
    Tab(TabArgs),
    /// Split the focused pane
    Split(SplitArgs),
    /// Archive the active tab
    Archive,
    /// Manage saved favorite blueprints
    Favorite(FavoriteArgs),
    /// Launch a new tab connected to an SSH host alias
    Ssh { alias: String },
    /// Reload ~/.config/termul/config.toml on the running daemon
    ReloadConfig,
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

#[derive(Debug, Args)]
struct FavoriteArgs {
    #[command(subcommand)]
    cmd: FavoriteCmd,
}

#[derive(Debug, Subcommand)]
enum FavoriteCmd {
    /// List saved favorite blueprints
    List,
    /// Spawn a saved favorite blueprint by name
    Spawn { name: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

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
        None => run_client(None, true).await,
        Some(Commands::Attach { window }) => {
            // `termul attach` with no name attaches to default (creating if daemon just booted);
            // `termul attach <name>` requires the named window to already exist.
            let create_if_missing = window.is_none();
            run_client(window, create_if_missing).await
        }
        Some(Commands::New { window }) => run_client(window, true).await,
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
        Some(Commands::SetupKeys { terminal, apply }) => run_setup_keys(terminal, apply),
        Some(Commands::Tab(TabArgs {
            cmd: TabCmd::New { title, cmd },
        })) => send_action(CommandAction::NewTab { title, cmd }).await,
        Some(Commands::Split(args)) => {
            let axis = if args.vertical {
                Axis::Vertical
            } else {
                let _ = args.horizontal;
                Axis::Horizontal
            };
            send_action(CommandAction::Split(axis)).await
        }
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
            FavoriteCmd::Spawn { name } => {
                let Some(snap) = query_status().await? else {
                    anyhow::bail!("no termul server running");
                };
                if let Some(fav) = snap.favorites.iter().find(|f| f.name == name) {
                    send_action(CommandAction::SpawnFavorite(fav.id.clone())).await?;
                    Ok(())
                } else {
                    anyhow::bail!("favorite '{name}' not found");
                }
            }
        },
        Some(Commands::Ssh { alias }) => send_action(CommandAction::LaunchSsh { alias }).await,
        Some(Commands::ReloadConfig) => {
            if !send_action_if_running(CommandAction::ReloadConfig).await? {
                println!("No termul server running.");
            }
            Ok(())
        }
    }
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
}
