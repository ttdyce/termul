termul — Complete V1 Architecture & Implementation Plan

termul is a local-first, Unix-only terminal multiplexer written in Rust. It replaces tmux's inverted terminology and configuration tax with browser-grade tab management, zero-config visual polish, BSP splits, reboot-resilient persistence, and zero-setup SSH context awareness.

1. Product Scope & Mental Model

Core Vocabulary

Concept	Role	Replaces (tmux)
Window	Top-level workspace (e.g., work, termul, ops). Independent tab list; multiple terminal windows can attach to different termul Windows simultaneously.	Session
Tab	A focused task inside a Window. Lives in the tab bar; supports pinning, favoriting, and auto-archiving.	Window
Split	A terminal surface arranged in a Binary Space Partitioning (BSP) tree inside a Tab.	Pane
Archive	Background drawer for idle or explicitly shelved Tabs, searchable via fuzzy switcher and restorable with scrollback intact.	(none)

Explicit V1 Non-Goals

⚬ No Windows / ConPTY support: Unix-only (macOS + Linux) to leverage POSIX PTYs, Unix domain sockets, tcgetpgrp, /proc, and macOS sysctl directly.
⚬ No built-in remote client–server streaming: Local Unix-socket daemon only (SSH workflows run naturally inside splits and are surfaced natively in the UI).
⚬ No plugin scripting language: Clean optional TOML config with hot-reload plus a scriptable CLI cover 95% of real workflows without runtime overhead.

2. Feature Specification

2.1 Pretty Defaults Out of the Box

⚬ Status & Tab Bar Layout: Clean top or bottom bar with 24-bit truecolor, Nerd Font icons (with automatic clean-ASCII fallback), and 4 built-in themes (tokyo-night, catppuccin-mocha, rose-pine, minimal).

[📌 api] [📌 db] │ termul · cargo [2] │ prod-db │         │ ⇄ prod-db │ ★ │ 🗄 7
─────────────────┴────────────────────┴─────────┴─────────┴───────────┴───┴──────
  Pinned Tabs        Active Tabs (with split count)        SSH Pill   Fav  Archive


⚬ Smart Auto-Naming: Combines OSC 7 (instant shell CWD reporting) with OS foreground process inspection. A tab running cargo watch inside ~/code/termul labels itself termul · cargo; an SSH split labels itself with its local SSH alias (prod-db). Manual renames override auto-naming.
⚬ Native Mouse & Clipboard: Click tabs to focus, drag tabs to reorder, drag split borders to resize, scroll wheel enters scrollback naturally, and drag-selecting text copies straight to the system clipboard via OSC 52.
⚬ Built-in Overlays: Zero-memorization discovery via Quick Switcher (Cmd+P), Command Palette (Shift+Cmd+P), Scrollback Search (Cmd+F), and Archive Drawer (Ctrl+Space A).

2.2 First-Class Tab Lifecycle

⚬ Pinned Tabs:
  ⚬ Locked to the left prefix of the tab bar in compact width (icon + short label).
  ⚬ Immune to auto-archiving and TTL deletion.
  ⚬ Close-guarded: x prompts or refuses until unpinned or force-closed.
⚬ Favorite Tabs (Resurrectable Blueprints):
  ⚬ Starring a Tab saves a reusable blueprint capturing its entire SplitNode BSP tree (axes, ratios, each split's cwd, and optional startup command / SSH command).
  ⚬ Pinned to the top of the Quick Switcher (Cmd+P) and spawnable fresh in any Window with one keystroke.
⚬ Two-Tier Auto-Archive:
  ⚬ A background daemon sweep checks unpinned Active tabs every 60 seconds.
  ⚬ When now - max(last_focused_at, last_output_at) exceeds archive.idle_timeout (default 2h):
    1. Cold Archive (All splits idle — no foreground child process): Compress each split's VT grid + scrollback with zstd, persist to SQLite, send SIGHUP to idle shells, and close PTY file descriptors to free RAM.
    2. Warm Archive (Any split running a foreground process, including SSH): Keep PTYs alive silently in the daemon and move the Tab into the Archive drawer with a live status indicator (● running: cargo watch or ● ⇄ prod-db). If the foreground process later exits and remains idle, automatically demote Warm → Cold.
  ⚬ Restore: Opening a Warm tab re-attaches instantly; opening a Cold tab spawns fresh shells in each split's saved cwd and hydrates the VT scrollback buffer from SQLite.

2.3 Reboot Survival & Retention Sweeper

⚬ Continuous Checkpointing: Window/Tab/Split topology mutations write immediately to SQLite (WAL mode). Scrollback snapshots flush every 5 minutes, on client detach, and on SIGTERM.
⚬ Lazy Post-Reboot Hydration: On first launch after reboot, the daemon restores the Window/Tab/Split state from SQLite. Only the active Tab spawns live PTYs immediately (with scrollback hydrated); background Tabs remain lightweight cold stubs until focused, keeping startup instantaneous.
⚬ Auto-Delete Retention TTL: Configurable duration ("24h", "7d", "14d", "30d", "never"), defaulting to 14d. Runs on daemon startup and hourly. Only deletes ColdArchived non-favorite tabs older than the retention window; Pinned, Warm-archived, and Favorite tabs are never deleted.

2.4 Local-Definition SSH Context Indicator

Displays the exact local host alias typed in ssh [name] with zero configuration on remote servers.

⚬ UI Placement:
  ⚬ Status Bar Pill: Right-aligned ⇄ [alias] pill dynamically tracking the currently focused split. Hides automatically when focus moves to a local split.
  ⚬ Per-Split Border Badge: Unfocused SSH splits keep a muted [⇄ alias] label in their top border to prevent accidental commands in the wrong split.
  ⚬ Environment Danger Tinting: Built-in glob styling (e.g., prod* tinted red with ⚠, staging* amber, default cyan).
⚬ Zero-Remote Detection:
  ⚬ Reads foreground process argv directly from the local OS (post-alias expansion, so alias db="ssh prod-db" resolves cleanly to prod-db).
  ⚬ Runs a dedicated OpenSSH argv parser that skips all value-taking flags (-B -b -c -D -E -e -F -I -i -J -L -l -m -O -o -P -p -Q -R -S -W -w) and boolean flags (-4 -6 -A -a -C -f -G -g -K -k -M -N -n -q -s -T -t -V -v -X -x -Y -y, including combined flags like -Atv) to extract the exact destination alias, optional user@, and -J jump host.
  ⚬ Recognizes common wrappers (mosh, autossh, et, tailscale ssh, gcloud compute ssh).
⚬ Cross-Feature Integration:
  ⚬ Warm Archive: Active SSH splits are never Cold-reaped.
  ⚬ Favorites: Starring an SSH tab captures the ssh [name] command in the blueprint.
  ⚬ Reboot Recovery: Never auto-executes ssh blindly after reboot (avoids surprise 2FA/timeouts). Hydrates scrollback and displays a muted banner: Last session: ssh prod-db — press Enter to reconnect.
  ⚬ Quick Switcher: Indexes non-wildcard Host entries from ~/.ssh/config so Cmd+P can jump to an active SSH split or launch a new ssh [name] tab.

3. Input Architecture & Keymap

Because terminal emulators historically intercept Cmd (Super) shortcuts on macOS, termul uses a three-layer input strategy:

1. Kitty Keyboard Protocol (CSI u): Sent on client attach via crossterm (DISAMBIGUATE_ESCAPE_CODES | REPORT_ALL_KEYS_AS_ESCAPE_CODES) so modern terminals (Ghostty, Kitty, WezTerm, Foot, iTerm2) forward Cmd and Shift+Cmd cleanly.
2. One-Command Host Helper (termul setup-keys <terminal>): Prints or appends the minimal passthrough bindings for Ghostty, WezTerm, Kitty, and iTerm2 so host apps stop swallowing Cmd+F, Cmd+P, and Shift+Cmd+P.
3. Universal Prefix Fallback: Every direct shortcut maps to a Ctrl+Space chord that works out of the box in any Unix terminal.

Default V1 Keybindings

Action	Direct Shortcut	Prefix Chord (Ctrl+Space, then...)
Quick Switcher (Tabs, Favorites, Archive, SSH Hosts)	Cmd+P	p
Command Palette (All actions)	Shift+Cmd+P	: or Space
Search Scrollback (Active Split)	Cmd+F	/
New Tab	Cmd+T (optional)	c
Close Split / Tab (guarded if pinned)	—	x
Split Right / Split Down	—	\ or v / - or s
Focus Split (Directional)	—	h j k l or Arrow keys
Resize Split	—	H J K L
Zoom / Unzoom Active Split	—	z
Pin / Unpin Tab	—	i
Save Tab as Favorite	—	*
Archive Tab Now	—	a
Open Archive Drawer	—	A
Switch / Create Window	—	w
Detach Client	—	d

4. System Architecture & Cargo Workspace

Even for local use, a client–server Unix-socket daemon ensures closing your terminal app never kills running servers or SSH tunnels, and multiple terminal windows share a single Archive and Favorites store.

XDG Paths (Linux & macOS)

⚬ Daemon Socket: $XDG_RUNTIME_DIR/termul.sock → fallback $TMPDIR/termul-$UID/termul.sock (0700 permissions)
⚬ State & Scrollback DB: ~/.local/share/termul/state.db
⚬ User Config: ~/.config/termul/config.toml (optional; live hot-reload via notify)

Workspace Layout

termul/
├── Cargo.toml
└── crates/
    ├── termul-proto/     # IPC message enums, cell diff structs, key events (serde + postcard)
    ├── termul-core/      # Window/Tab/SplitNode BSP tree, OpenSSH argv parser, config schema
    ├── termul-store/     # SQLite WAL persistence, migrations, zstd blobs, 14d TTL sweeper
    ├── termul-server/    # Unix daemon, POSIX PTYs, alacritty_terminal VT engine, OS process inspector
    ├── termul-client/    # Raw TUI renderer, CSI u input, ratatui overlays, nucleo fuzzy matcher
    └── termul/           # Single static CLI binary (auto-starts daemon, subcommands, setup-keys)


Key Crate Stack

⚬ Async & IPC: tokio (Unix domain sockets) + postcard (compact length-prefixed binary framing)
⚬ PTY & Unix Inspection: nix + libc (direct openpty, TIOCSWINSZ, tcgetpgrp, proc_pidinfo/KERN_PROCARGS2 on macOS, /proc on Linux)
⚬ VT Emulation: alacritty_terminal (battle-tested VT100/xterm/truecolor/damage-tracking grid)
⚬ Rendering & Overlays:
  ⚬ Splits: Custom front/back cell buffer diffing driven by alacritty_terminal damage regions, coalesced on an 8 ms (~120 Hz) frame tick so noisy stdout never blocks input.
  ⚬ Chrome & Overlays: ratatui + crossterm + nucleo-matcher (fast fuzzy matching for Quick Switcher, Command Palette, Archive Drawer, and Scrollback Search).
⚬ Persistence & Config: rusqlite (bundled SQLite) + zstd + serde + toml + humantime + notify + clap

Core Domain Models (termul-core)

pub struct Window {
    pub id: WindowId,
    pub name: String,
    pub active_tab: TabId,
    pub tabs: Vec<TabId>, // Pinned tabs always sorted to prefix
}

pub struct Tab {
    pub id: TabId,
    pub title_override: Option<String>,
    pub pinned: bool,
    pub favorite_id: Option<FavoriteId>,
    pub lifecycle: TabLifecycle,
    pub root: SplitNode,
    pub focused_split: SplitId,
    pub zoomed_split: Option<SplitId>,
    pub last_focused_at: i64,
    pub last_output_at: i64,
}

pub enum TabLifecycle {
    Active,
    WarmArchived { archived_at: i64 },
    ColdArchived { archived_at: i64 },
}

pub enum SplitNode {
    Branch {
        axis: Axis,  // Horizontal | Vertical
        ratio: f32,  // clamped 0.1..=0.9
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
    Leaf(SplitLeaf),
}

pub struct SplitLeaf {
    pub id: SplitId,
    pub cwd: PathBuf,
    pub process_name: String,
    pub ssh: Option<SshContext>,
    pub pty_id: Option<PtyId>,
    pub pending_reconnect_cmd: Option<Vec<String>>, // Set on post-reboot SSH hydrate
}

pub struct SshContext {
    pub alias: String,             // Exact local `ssh [name]` alias
    pub user: Option<String>,
    pub jump_host: Option<String>,
    pub raw_command: Vec<String>,
}


Unix Foreground Process & SSH Inspector (termul-server)

Polls every 500 ms for the focused split (and every 5 s for background splits):

1. Call tcgetpgrp(pty_master_fd) → compare fg_pgid with root shell PGID.
2. If fg_pgid == shell_pgid: split is idle (ssh = None, eligible for Cold Archive after timeout).
3. If fg_pgid != shell_pgid: resolve process name, fallback CWD, and argv:
  ⚬ Linux: /proc/{pid}/comm, /proc/{pid}/cwd, /proc/{pid}/cmdline
  ⚬ macOS: proc_pidinfo (PROC_PIDTBSDINFO, PROC_PIDVNODEPATHINFO) + sysctl([CTL_KERN, KERN_PROCARGS2, pid])
4. Feed argv to termul_core::ssh::parse_ssh_argv(&argv) to update SplitLeaf.ssh.

5. IPC Protocol & Persistence Schema

IPC Framing (termul-proto)

Length-prefixed (u32 LE + postcard payload) bidirectional frames over Unix socket:

#[derive(Serialize, Deserialize)]
pub enum ClientMsg {
    Hello { protocol_version: u16, cols: u16, rows: u16, window: Option<String> },
    Resize { cols: u16, rows: u16 },
    InputBytes { split_id: SplitId, bytes: Vec<u8> },
    Action(CommandAction),           // NewTab, Split(Axis), Focus(Dir), Pin, Favorite, Archive, Restore(TabId)...
    SearchScrollback { split_id: SplitId, query: String },
    Detach,
}

#[derive(Serialize, Deserialize)]
pub enum ServerMsg {
    Welcome { window_id: WindowId, state: UiSnapshot },
    StateDelta(UiSnapshot),          // Tab bar, split rects, SSH context pill, archive count
    GridDamage { split_id: SplitId, cursor: CursorState, dirty_cells: Vec<DirtyCell> },
    SearchResults { split_id: SplitId, matches: Vec<SearchHit> },
    Notification { level: NoticeLevel, text: String },
    Detached,
}


SQLite Schema (termul-store)

Initialized with PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;:

CREATE TABLE windows (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL UNIQUE,
    active_tab  TEXT,
    position    INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE tabs (
    id              TEXT PRIMARY KEY,
    window_id       TEXT NOT NULL REFERENCES windows(id) ON DELETE CASCADE,
    title_override  TEXT,
    pinned          INTEGER NOT NULL DEFAULT 0,
    favorite_id     TEXT REFERENCES favorites(id) ON DELETE SET NULL,
    lifecycle       TEXT NOT NULL CHECK (lifecycle IN ('active', 'warm_archived', 'cold_archived')),
    layout_json     TEXT NOT NULL,      -- Serialized SplitNode BSP tree (ids, axes, ratios)
    focused_split   TEXT NOT NULL,
    position        INTEGER NOT NULL,
    last_focused_at INTEGER NOT NULL,
    last_output_at  INTEGER NOT NULL,
    archived_at     INTEGER             -- Non-null when warm or cold archived
);

CREATE TABLE splits (
    id                    TEXT PRIMARY KEY,
    tab_id                TEXT NOT NULL REFERENCES tabs(id) ON DELETE CASCADE,
    cwd                   TEXT NOT NULL,
    process_name          TEXT NOT NULL DEFAULT '',
    ssh_context_json      TEXT,         -- Serialized Option<SshContext>
    scrollback_zstd       BLOB,         -- zstd-compressed VT lines + attributes
    scrollback_lines      INTEGER NOT NULL DEFAULT 0,
    updated_at            INTEGER NOT NULL
);

CREATE TABLE favorites (
    id              TEXT PRIMARY KEY,
    name            TEXT NOT NULL UNIQUE,
    layout_json     TEXT NOT NULL,      -- Blueprint SplitNode tree with per-split cwd & startup cmd
    created_at      INTEGER NOT NULL
);

CREATE INDEX idx_tabs_archive_ttl ON tabs(lifecycle, archived_at)
    WHERE lifecycle = 'cold_archived';


Retention Sweeper Query (startup + hourly):

DELETE FROM tabs
WHERE lifecycle = 'cold_archived'
  AND pinned = 0
  AND favorite_id IS NULL
  AND archived_at < unixepoch() - ?1;


(Cascading ON DELETE CASCADE automatically cleans up orphaned splits rows and their compressed scrollback blobs.)

6. Default Configuration (~/.config/termul/config.toml)

Completely optional—every field has sensible defaults baked into the binary:

theme = "tokyo-night"          # tokyo-night | catppuccin-mocha | rose-pine | minimal
tab_bar_position = "top"       # top | bottom
nerd_fonts = "auto"            # auto | true | false

[keys]
prefix = "ctrl+space"
quick_switcher = "cmd+p"
command_palette = "shift+cmd+p"
search = "cmd+f"

[archive]
enabled = true
idle_timeout = "2h"            # auto-archive unpinned idle tabs
retention = "14d"              # auto-delete cold archived tabs ("7d", "30d", "never")
scrollback_lines = 10000

[persistence]
restore_on_reboot = true
hydrate_strategy = "lazy"      # lazy | eager

[ssh]
enabled = true
show_user = "auto"             # never | always | auto (only if explicit user@ passed)
show_jump_host = false         # true renders "bastion → prod-db"
index_ssh_config_in_switcher = true
reconnect_prompt_on_reboot = true

[[ssh.styles]]
pattern = "prod*"
color = "red"
icon = "⚠"

[[ssh.styles]]
pattern = "staging*"
color = "yellow"
icon = "⇄"


7. Phased V1 Implementation Roadmap

Milestone	Scope	Exit Criteria
M1: Core Engine	Cargo workspace scaffold, termul-proto framing, auto-spawning Unix socket daemon, single POSIX PTY + alacritty_terminal grid, 8 ms coalesced cell-diff renderer.	Running termul launches a snappy truecolor shell, handles terminal resize, and survives closing and reattaching the client.
M2: Windows, Tabs, Splits & SSH	BSP SplitNode tree (create/close/focus/resize/zoom), top/bottom tab bar, OSC 7 smart naming, Unix process inspector (tcgetpgrp + /proc + KERN_PROCARGS2), OpenSSH argv parser + ⇄ [alias] status pill & split borders, mouse support, OSC 52 clipboard.	Daily-drivable local multiplexer with splits and live local-alias SSH indicators.
M3: Input & Overlays	Ctrl+Space prefix engine, Kitty keyboard protocol (CSI u) for Cmd+P / Shift+Cmd+P / Cmd+F, termul setup-keys, nucleo-matcher Quick Switcher (including ~/.ssh/config hosts), Command Palette, and inline Scrollback Search.	Every action is discoverable via Shift+Cmd+P; instant fuzzy jump and scrollback search work cleanly.
M4: Pin, Favorite & Auto-Archive	Left-locked pinned tabs with close guard, multi-split Favorite blueprints, two-tier Warm/Cold Auto-Archive ticker, Archive Drawer with live process/SSH status dots and instant restore.	Idle shells reap cleanly into Cold Archive while running servers and SSH stay alive in Warm Archive; Favorites respawn full split layouts.
M5: Persistence, Reboot & Polish	termul-store SQLite WAL + zstd scrollback snapshots, periodic & SIGTERM checkpointing, post-reboot lazy hydration + SSH reconnect banner, configurable 14-day TTL sweeper, TOML hot-reload, 4 built-in themes.	Killing the daemon or rebooting restores Windows, Tabs, Splits, and scrollback cleanly, and cold archives auto-prune after 14 days.
