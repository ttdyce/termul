<!-- Improved compatibility of back to top link: See: https://github.com/othneildrew/Best-README-Template/pull/73 -->
<a id="readme-top"></a>

<!-- PROJECT SHIELDS -->
[![Contributors][contributors-shield]][contributors-url]
[![Forks][forks-shield]][forks-url]
[![Stargazers][stars-shield]][stars-url]
[![Issues][issues-shield]][issues-url]
[![MIT License][license-shield]][license-url]



<!-- PROJECT LOGO -->
<br />
<div align="center">
  <a href="https://github.com/ttdyce/termul">
    <img src="readme-asset/logo.svg" alt="termul logo" width="80" height="80">
  </a>

  <h3 align="center">termul</h3>

  <p align="center">
    A local-first Unix terminal multiplexer with browser-grade tabs, BSP splits, and zero-setup SSH context — pretty out of the box.
    <br />
    <a href="man/termul.1"><strong>Explore the docs »</strong></a>
    <br />
    <br />
    <a href="#visual-tour">View Screenshots</a>
    &middot;
    <a href="https://github.com/ttdyce/termul/issues/new?labels=bug">Report Bug</a>
    &middot;
    <a href="https://github.com/ttdyce/termul/issues/new?labels=enhancement">Request Feature</a>
  </p>
</div>



<!-- TABLE OF CONTENTS -->
<details>
  <summary>Table of Contents</summary>
  <ol>
    <li>
      <a href="#about-the-project">About The Project</a>
      <ul>
        <li><a href="#visual-tour">Visual Tour</a></li>
        <li><a href="#key-features">Key Features</a></li>
        <li><a href="#built-with">Built With</a></li>
      </ul>
    </li>
    <li>
      <a href="#getting-started">Getting Started</a>
      <ul>
        <li><a href="#prerequisites">Prerequisites</a></li>
        <li><a href="#installation">Installation</a></li>
        <li><a href="#optional-key-passthrough">Optional Key Passthrough (macOS &amp; Terminal Emulators)</a></li>
      </ul>
    </li>
    <li>
      <a href="#usage">Usage</a>
      <ul>
        <li><a href="#mental-model">Mental Model</a></li>
        <li><a href="#essential-shortcuts">Essential Shortcuts</a></li>
        <li><a href="#cli-commands">CLI Commands</a></li>
        <li><a href="#configuration">Configuration</a></li>
      </ul>
    </li>
    <li><a href="#roadmap">Roadmap</a></li>
    <li><a href="#contributing">Contributing</a></li>
    <li><a href="#license">License</a></li>
    <li><a href="#contact">Contact</a></li>
    <li><a href="#acknowledgments">Acknowledgments</a></li>
  </ol>
</details>



<!-- ABOUT THE PROJECT -->
## About The Project

[![termul default Obsidian workspace layout captured live with 3-pane BSP splits and rounded bottom dock][workspace-screenshot]][repo-url]

Most terminal multiplexers give you a blank green bar and expect a weekend of dotfile tuning before they feel pleasant to use. **termul** takes the opposite approach: a **batteries-included** Unix-only terminal multiplexer written in Rust that looks cohesive and works intuitively on your very first run — no config file required.

Run `termul` and you immediately get:
* **Browser-grade tabs** with smart auto-naming, pinning, favorites, drag-to-reorder, and click-to-focus.
* **Balanced visual polish** with truecolor rounded dock chrome, viewport padding, subtle inactive-split dimming, and Nerd Font icons (with automatic Unicode/ASCII fallback).
* **Zero-setup SSH awareness** that detects the exact local host alias from `ssh`, highlights `prod*` and `staging*` environments automatically, and never blindly reconnects after reboot.
* **Reboot-resilient persistence** powered by a lightweight local Unix-socket daemon and SQLite (WAL mode) with zstd-compressed scrollback archiving.

<p align="right">(<a href="#readme-top">back to top</a>)</p>



### Visual Tour

<p align="center">
  <img src="readme-asset/command-palette.svg" alt="termul Command Palette overlay captured live over a 3-pane workspace" width="100%">
  <br />
  <em>Live capture of the zero-memorization Command Palette (<code>Shift+Cmd+P</code> or <code>Ctrl+Space :</code>) floating over an optically dimmed 3-pane workspace.</em>
</p>

<br />

<p align="center">
  <img src="readme-asset/sidebar-search.svg" alt="termul Tokyo Night left sidebar layout with live scrollback search over cargo test output" width="100%">
  <br />
  <em>Live capture after hot-reloading <code>config.toml</code> (<code>termul reload-config</code>) to the <code>tokyo-night</code> theme with a left sidebar and floating per-split scrollback search (<code>Ctrl+Space /</code>) highlighting 14 matches across <code>cargo test</code> output.</em>
</p>

<p align="right">(<a href="#readme-top">back to top</a>)</p>



### Key Features

* **Batteries-Included Themes & Layout**
  * 7 built-in themes: `obsidian` (default), `terminal`, `paper` (light), `tokyo-night`, `catppuccin-mocha`, `rose-pine`, and `minimal`.
  * Repositionable tab/status bar (`top`, `bottom`, `left`, or `right`), configurable viewport `[padding]`, inactive split dimming, and a live Settings dialog (`Cmd+,`).
  * Native mouse support: click tabs, drag to reorder tabs, drag split borders to resize, scroll wheel into scrollback, and drag-select to copy via OSC 52.
* **First-Class Tab Lifecycle**
  * **Pinned Tabs**: locked to the prefix, immune to auto-archiving and TTL cleanup, and close-guarded.
  * **Favorite Blueprints**: save any multi-split BSP layout (including CWDs and SSH commands) and respawn it in one step.
  * **Two-Tier Auto-Archive**: idle unpinned tabs sweep into the Archive drawer — **Warm** keeps active processes (like `ssh` or dev servers) alive silently; **Cold** compresses VT scrollback with zstd into SQLite and frees RAM until restored (14-day default TTL).
* **Zero-Setup SSH Context**
  * Automatically reads local foreground process arguments to display the exact SSH host alias — works with shell aliases and zero remote configuration.
  * Danger-tinted status pill and split border badges (`prod*` red `⚠`, `staging*` amber `⇄`), `~/.ssh/config` host indexing, and safe post-reboot reconnect banners.
* **Search, Navigation & Safety**
  * Independent per-split scrollback search (`Cmd+F` with regex and URL/path/SHA/IP/number presets), tab-level on-screen search (`Cmd+F Cmd+F`), and cross-tab **Global Search** (`Shift+Cmd+F`).
  * Full vi-style **Scrollback Mode** (`Ctrl+Space [`), **PathPicker** (`Ctrl+Space f`) to extract file paths and URLs from output, **Synchronized Typing** (`termul pane sync`), optional **Vim/Neovim split navigation** (`vim_navigator = true`), and scrollable **newline paste confirmation**.

<p align="right">(<a href="#readme-top">back to top</a>)</p>



### Built With

* [![Rust][Rust-shield]][Rust-url]
* [![Tokio][Tokio-shield]][Tokio-url]
* [![Ratatui][Ratatui-shield]][Ratatui-url]
* [![alacritty_terminal][Alacritty-shield]][Alacritty-url]
* [![SQLite][SQLite-shield]][SQLite-url]

<p align="right">(<a href="#readme-top">back to top</a>)</p>



<!-- GETTING STARTED -->
## Getting Started

`termul` is Unix-native (macOS, Linux, and Windows via WSL — no native Windows/ConPTY) and ships as a single static CLI binary that auto-starts its local background daemon on demand.

### Prerequisites

* macOS, Linux, or Windows (via WSL)
* Rust toolchain (`rustc` and `cargo` via [rustup](https://rustup.rs/))

### Installation

1. Clone the repository
   ```sh
   git clone https://github.com/ttdyce/termul.git
   cd termul
   ```
2. Install the `termul` binary with Cargo
   ```sh
   cargo install --path crates/termul
   ```
   *(Or build a release binary manually with `cargo build --release` and copy `target/release/termul` onto your `PATH`.)*
3. Launch `termul`
   ```sh
   termul
   ```

<a id="optional-key-passthrough"></a>
### Optional Key Passthrough (macOS & Terminal Emulators)

Every action works out of the box across macOS, Linux, and Windows (WSL) terminals via the `Ctrl+Space` prefix. On macOS, if you also want native `Cmd+P`, `Shift+Cmd+P`, `Cmd+F`, `Shift+Cmd+F`, `Cmd+T`, and `Cmd+,` shortcuts inside your terminal emulator, `termul` includes a one-command helper for `ghostty`, `kitty`, `alacritty`, `wezterm`, and `iterm2`:

```sh
# Print passthrough snippet
termul setup-keys ghostty

# Automatically apply to Ghostty, Kitty, or Alacritty config
termul setup-keys ghostty --apply
```

On Linux and Windows (WSL), you can remap any direct shortcut under `[keys]` in `~/.config/termul/config.toml` (for example, binding `alt+p` or `ctrl+shift+p` if your terminal reserves `Super`).

<p align="right">(<a href="#readme-top">back to top</a>)</p>



<!-- USAGE EXAMPLES -->
## Usage

### Mental Model

`termul` uses browser-style terminology instead of `tmux`'s inverted labels:

| termul | Role | Replaces (`tmux`) |
| --- | --- | --- |
| **Window** | Top-level workspace with its own tab list (e.g. `work`, `ops`). Multiple terminal windows can attach to different termul Windows simultaneously. | Session |
| **Tab** | A focused task inside a Window. Supports pinning, favoriting, and auto-archiving. | Window |
| **Split** | A terminal surface arranged in a Binary Space Partitioning (BSP) tree inside a Tab. | Pane |
| **Archive** | Drawer for idle or shelved Tabs, restorable with scrollback intact. | *(none)* |

### Essential Shortcuts

The default command prefix is **`Ctrl+Space`** (press twice to pass `Ctrl+Space` through to the active pane). Run `termul keys` or press `Ctrl+Space ?` anytime to browse all configured shortcuts.

| Action | Direct Shortcut | Prefix Chord (`Ctrl+Space` …) |
| --- | --- | --- |
| Command Palette | `Shift+Cmd+P` | `:` or `Space` |
| Recent Tab Switcher | `Cmd+P` / `Ctrl+Tab` | `p` |
| Search Scrollback (per split) | `Cmd+F` | `/` |
| On-Screen Search (active tab) | `Cmd+F` `Cmd+F` | — |
| Global Search (all open tabs) | `Shift+Cmd+F` | — |
| New Tab / Close Split or Tab | `Cmd+T` / — | `c` / `x` |
| Split Right / Split Down | — | `\` / `-` |
| Focus / Resize Split | — | `h j k l` (or Arrows) / `H J K L` |
| Cycle Layout / Zoom Split | — | `=` / `z` |
| Pin Tab / Save Favorite | — | `i` / `*` |
| Archive Tab / Archive Drawer | — | `a` / `A` |
| Scrollback Mode (vi keys) | Mouse wheel up | `[` or `PageUp` |
| PathPicker / Copy CWD | — | `f` / `Y` |
| Settings / Shortcuts Help | `Cmd+,` / — | — / `?` |
| Previous / Next Tab | `Shift+Left` / `Shift+Right` | `{` / `}` or `]` |
| Previous / Next / Last Window | `Ctrl+Shift+Left` / `Right` / `Opt+Tab` | `(` / `)` / — |
| Detach Client | — | `d` |

### CLI Commands

```sh
termul                          # Attach to the default window (auto-starts daemon)
termul new work                 # Create or attach to a named window
termul ls                       # List windows, active tabs, favorites, and archive
termul tab new --title api --cmd cargo watch
termul split --horizontal       # Split focused pane side-by-side (or --vertical)
termul layout tiled             # Apply preset: next|even-h|even-v|main-h|main-v|tiled
termul pane sync                # Toggle synchronized typing across active tab splits
termul status-bar left          # Move bar: top | bottom | left | right
termul favorite save dev        # Save active tab BSP layout as a favorite blueprint
termul favorite spawn dev       # Spawn a saved favorite blueprint
termul ssh prod-db              # Open a new tab connected to an ~/.ssh/config alias
termul reload-config            # Hot-reload ~/.config/termul/config.toml
termul keys                     # Print all configured key bindings
termul kill-server              # Stop daemon cleanly and checkpoint state to SQLite
```

### Configuration

Configuration is completely optional. To customize defaults, create `~/.config/termul/config.toml` (changes hot-reload automatically):

```toml
theme = "obsidian"              # obsidian | terminal | paper | tokyo-night | catppuccin-mocha | rose-pine | minimal
tab_bar_position = "bottom"     # top | bottom | left | right
tab_bar_width = 24              # sidebar width for left/right placement
nerd_fonts = "auto"             # auto | true | false
dim_inactive_splits = true
vim_navigator = false           # Ctrl+h/j/k/l split switching with Vim/Neovim passthrough
repeat_timeout_ms = 600
confirm_paste_newlines = true
focus_follows_mouse = true

[padding]
left = 1
right = 1
bottom = 1
top = 0

[archive]
enabled = true
idle_timeout = "2h"
retention = "14d"               # duration or "never"
scrollback_lines = 10000

[persistence]
restore_on_reboot = true
hydrate_strategy = "lazy"       # lazy | eager

[ssh]
enabled = true
show_user = "auto"              # never | always | auto
show_jump_host = false
index_ssh_config_in_switcher = true
reconnect_prompt_on_reboot = true
```

_For the complete CLI and keybinding reference, refer to the bundled man page: [`man/termul.1`](man/termul.1) (generated via `cargo run -p termul -- man`)._

### Security & Reviewability (`ccore`)

All OS-level operations (`unsafe` code, filesystem access, local Unix sockets, PTY/process spawning, environment-variable reads, and SQLite file opens) are isolated in [`crates/ccore`](crates/ccore), written in plain, straightforward Rust. Every other crate in the workspace compiles with `#![forbid(unsafe_code)]` and denies direct OS/network APIs via [`clippy.toml`](clippy.toml). No crate in the workspace uses TCP/UDP/IP networking.

For a supervisor-oriented walkthrough and verification commands, see [`crates/ccore/SECURITY_REVIEW.md`](crates/ccore/SECURITY_REVIEW.md).

<p align="right">(<a href="#readme-top">back to top</a>)</p>



<!-- ROADMAP -->
## Roadmap

- [x] Browser-grade tabs, pinned tabs, favorites, and BSP split layouts
- [x] 7 built-in themes with rounded dock/sidebar chrome and live Settings (`Cmd+,`)
- [x] Two-tier auto-archive (Warm & Cold) with SQLite WAL + zstd scrollback compression
- [x] Zero-setup SSH host alias detection, danger tinting, and safe reboot reconnect banners
- [x] Per-split scrollback search (regex & presets), tab-level screen search, and Global Search
- [x] Vi-style Scrollback Mode, PathPicker, synchronized typing, and `setup-keys` helper
- [ ] Prebuilt release binaries & Homebrew formula
- [ ] Publish to crates.io
- [ ] Ready-to-copy shell integration snippets (OSC 7 CWD reporting for zsh/bash/fish)

See the [open issues](https://github.com/ttdyce/termul/issues) for a full list of proposed features (and known issues).

<p align="right">(<a href="#readme-top">back to top</a>)</p>



<!-- CONTRIBUTING -->
## Contributing

Contributions are what make the open source community such an amazing place to learn, inspire, and create. Any contributions you make are **greatly appreciated**.

If you have a suggestion that would make this better, please fork the repo and create a pull request. You can also simply open an issue with the tag "enhancement".
Don't forget to give the project a star! Thanks again!

1. Fork the Project
2. Create your Feature Branch (`git checkout -b feature/AmazingFeature`)
3. Make your changes and run `cargo test` (if you changed CLI commands, shortcuts, or config options, also regenerate the man page with `cargo run -p termul -- man > man/termul.1`)
4. Commit your Changes (`git commit -m 'Add some AmazingFeature'`)
5. Push to the Branch (`git push origin feature/AmazingFeature`)
6. Open a Pull Request

### Top contributors:

<a href="https://github.com/ttdyce/termul/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=ttdyce/termul" alt="contrib.rocks image" />
</a>

<p align="right">(<a href="#readme-top">back to top</a>)</p>



<!-- LICENSE -->
## License

Distributed under the MIT License. See `LICENSE.txt` for more information.

<p align="right">(<a href="#readme-top">back to top</a>)</p>



<!-- CONTACT -->
## Contact

Author: ttdyce - i@ttdyce.com

Project Link: [https://github.com/ttdyce/termul](https://github.com/ttdyce/termul)

<p align="right">(<a href="#readme-top">back to top</a>)</p>



<!-- ACKNOWLEDGMENTS -->
## Acknowledgments

Big Thanks!

* Inspired by
  * [tmux](https://github.com/tmux/tmux)
  * [Zellij](https://github.com/zellij-org/zellij)
  * [Best-README-Template](https://github.com/othneildrew/Best-README-Template)

* Dependencies & Tools
  * [alacritty_terminal](https://github.com/alacritty/alacritty)
  * [ratatui](https://github.com/ratatui/ratatui)
  * [crossterm](https://github.com/crossterm-rs/crossterm)
  * [tokio](https://github.com/tokio-rs/tokio)
  * [nucleo-matcher](https://github.com/helix-editor/nucleo)
  * [rusqlite](https://github.com/rusqlite/rusqlite)
  * [zstd](https://github.com/gyscos/zstd-rs)
  * [clap](https://github.com/clap-rs/clap)
  * [nix](https://github.com/nix-rust/nix)
  * [Img Shields](https://shields.io)

<p align="right">(<a href="#readme-top">back to top</a>)</p>



<!-- MARKDOWN LINKS & IMAGES -->
<!-- https://www.markdownguide.org/basic-syntax/#reference-style-links -->
[contributors-shield]: https://img.shields.io/github/contributors/ttdyce/termul.svg?style=for-the-badge
[contributors-url]: https://github.com/ttdyce/termul/graphs/contributors
[forks-shield]: https://img.shields.io/github/forks/ttdyce/termul.svg?style=for-the-badge
[forks-url]: https://github.com/ttdyce/termul/network/members
[stars-shield]: https://img.shields.io/github/stars/ttdyce/termul.svg?style=for-the-badge
[stars-url]: https://github.com/ttdyce/termul/stargazers
[issues-shield]: https://img.shields.io/github/issues/ttdyce/termul.svg?style=for-the-badge
[issues-url]: https://github.com/ttdyce/termul/issues
[license-shield]: https://img.shields.io/github/license/ttdyce/termul.svg?style=for-the-badge
[license-url]: https://github.com/ttdyce/termul/blob/main/LICENSE.txt
[repo-url]: https://github.com/ttdyce/termul
[workspace-screenshot]: readme-asset/workspace-layout.svg
[Rust-shield]: https://img.shields.io/badge/Rust-000000?style=for-the-badge&logo=rust&logoColor=white
[Rust-url]: https://www.rust-lang.org/
[Tokio-shield]: https://img.shields.io/badge/Tokio-0f172a?style=for-the-badge&logo=rust&logoColor=white
[Tokio-url]: https://tokio.rs/
[Ratatui-shield]: https://img.shields.io/badge/Ratatui-1e293b?style=for-the-badge&logo=gnometerminal&logoColor=white
[Ratatui-url]: https://ratatui.rs/
[Alacritty-shield]: https://img.shields.io/badge/alacritty__terminal-F46D01?style=for-the-badge&logo=alacritty&logoColor=white
[Alacritty-url]: https://github.com/alacritty/alacritty
[SQLite-shield]: https://img.shields.io/badge/SQLite-003B57?style=for-the-badge&logo=sqlite&logoColor=white
[SQLite-url]: https://www.sqlite.org/
