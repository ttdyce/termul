use crate::Rect;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::Path;
use tracing::warn;

const MAX_DURATION_SECS: u64 = i64::MAX as u64;
pub const DEFAULT_SIDEBAR_WIDTH: u16 = 24;
pub const DEFAULT_PADDING_LEFT: u16 = 1;
pub const DEFAULT_PADDING_RIGHT: u16 = 1;
pub const DEFAULT_PADDING_BOTTOM: u16 = 1;
pub const DEFAULT_PADDING_TOP: u16 = 0;
pub const MAX_PADDING: u16 = 8;

fn default_tab_bar_width() -> u16 {
    DEFAULT_SIDEBAR_WIDTH
}

fn default_dim_inactive_splits() -> bool {
    true
}

fn default_repeat_timeout_ms() -> u64 {
    600
}

fn default_confirm_paste_newlines() -> bool {
    true
}

#[derive(Debug)]
pub enum ConfigError {
    Io(std::io::Error),
    Parse(toml::de::Error),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "failed to read config: {err}"),
            Self::Parse(err) => write!(f, "failed to parse config: {err}"),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Parse(err) => Some(err),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub theme: String,
    #[serde(alias = "status_bar_position")]
    pub tab_bar_position: TabBarPosition,
    #[serde(default = "default_tab_bar_width", alias = "status_bar_width")]
    pub tab_bar_width: u16,
    pub nerd_fonts: NerdFontsMode,
    #[serde(default = "default_dim_inactive_splits")]
    pub dim_inactive_splits: bool,
    pub default_shell: Option<String>,
    pub set_titles: bool,
    pub use_pane_title: bool,
    pub vim_navigator: bool,
    #[serde(default = "default_repeat_timeout_ms")]
    pub repeat_timeout_ms: u64,
    #[serde(default = "default_confirm_paste_newlines")]
    pub confirm_paste_newlines: bool,
    pub padding: PaddingConfig,
    pub keys: KeysConfig,
    pub archive: ArchiveConfig,
    pub persistence: PersistenceConfig,
    pub ssh: SshConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            theme: "obsidian".to_string(),
            tab_bar_position: TabBarPosition::Bottom,
            tab_bar_width: DEFAULT_SIDEBAR_WIDTH,
            nerd_fonts: NerdFontsMode::Auto,
            dim_inactive_splits: true,
            default_shell: None,
            set_titles: false,
            use_pane_title: false,
            vim_navigator: false,
            repeat_timeout_ms: default_repeat_timeout_ms(),
            confirm_paste_newlines: true,
            padding: PaddingConfig::default(),
            keys: KeysConfig::default(),
            archive: ArchiveConfig::default(),
            persistence: PersistenceConfig::default(),
            ssh: SshConfig::default(),
        }
    }
}

impl Config {
    /// Loads and strictly parses configuration from `path`, returning an error if missing,
    /// unreadable, or invalid TOML (suitable for hot-reload so bad edits do not reset config).
    pub fn load_checked(path: &Path) -> Result<Self, ConfigError> {
        let raw = std::fs::read_to_string(path).map_err(ConfigError::Io)?;
        toml::from_str::<Config>(&raw).map_err(ConfigError::Parse)
    }

    /// Loads configuration from `path`, falling back to built-in defaults if missing or invalid.
    /// Logs a warning on non-`NotFound` I/O errors and TOML syntax errors.
    pub fn load_from_path(path: &Path) -> Self {
        match Self::load_checked(path) {
            Ok(cfg) => cfg,
            Err(ConfigError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                Self::default()
            }
            Err(err) => {
                warn!("failed to load config at {}: {err}; using defaults", path.display());
                Self::default()
            }
        }
    }

    /// Serializes configuration to TOML and writes it atomically to `path`.
    pub fn save_to_path(&self, path: &Path) -> Result<(), std::io::Error> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            crate::paths::ensure_dir_mode(parent, 0o700)
                .map_err(|e| std::io::Error::other(e.to_string()))?;
        }
        let body =
            toml::to_string_pretty(self).map_err(|e| std::io::Error::other(e.to_string()))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let tmp = parent.join(format!(".config.toml.tmp.{}", uuid::Uuid::new_v4()));
        std::fs::write(&tmp, body)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        if let Err(err) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(())
    }

    /// Returns effective outer viewport padding clamped to the current terminal dimensions.
    pub fn effective_padding(&self, cols: u16, rows: u16) -> PaddingConfig {
        self.padding
            .effective_for_size(cols, rows, self.tab_bar_position)
    }

    /// Computes `(bar_rect, content_rect)` taking `tab_bar_position`, `tab_bar_width`,
    /// and outer viewport `padding` into account.
    pub fn layout_rects(&self, cols: u16, rows: u16) -> (Rect, Rect) {
        self.tab_bar_position
            .layout_rects_with_padding(cols, rows, self.tab_bar_width, self.padding)
    }
}

/// Configurable outer viewport padding in terminal cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PaddingConfig {
    pub left: u16,
    pub right: u16,
    pub bottom: u16,
    pub top: u16,
}

impl Default for PaddingConfig {
    fn default() -> Self {
        Self {
            left: DEFAULT_PADDING_LEFT,
            right: DEFAULT_PADDING_RIGHT,
            bottom: DEFAULT_PADDING_BOTTOM,
            top: DEFAULT_PADDING_TOP,
        }
    }
}

impl PaddingConfig {
    pub const ZERO: Self = Self {
        left: 0,
        right: 0,
        bottom: 0,
        top: 0,
    };

    pub fn is_zero(self) -> bool {
        self.left == 0 && self.right == 0 && self.bottom == 0 && self.top == 0
    }

    pub fn clamped(self) -> Self {
        Self {
            left: self.left.min(MAX_PADDING),
            right: self.right.min(MAX_PADDING),
            bottom: self.bottom.min(MAX_PADDING),
            top: self.top.min(MAX_PADDING),
        }
    }

    /// Dynamically collapses padding on small terminals so the content and tab bar
    /// always keep usable non-zero dimensions.
    pub fn effective_for_size(self, cols: u16, rows: u16, pos: TabBarPosition) -> Self {
        let p = self.clamped();
        let min_inner_w: u16 = if pos.is_vertical() { 24 } else { 16 };
        let min_inner_h: u16 = if pos.is_vertical() { 6 } else { 8 };
        let avail_x = cols.saturating_sub(min_inner_w);
        let avail_y = rows.saturating_sub(min_inner_h);

        let fit_pair = |a: u16, b: u16, budget: u16| -> (u16, u16) {
            if a.saturating_add(b) <= budget {
                return (a, b);
            }
            if a == b {
                let each = a.min(budget / 2);
                return (each, each);
            }
            let half = budget / 2;
            let a_fit = a.min(half);
            let b_fit = b.min(budget.saturating_sub(a_fit));
            let rem = budget.saturating_sub(a_fit.saturating_add(b_fit));
            (a_fit.saturating_add(rem.min(a.saturating_sub(a_fit))), b_fit)
        };

        let (left, right) = fit_pair(p.left, p.right, avail_x);
        let (top, bottom) = fit_pair(p.top, p.bottom, avail_y);
        Self {
            left,
            right,
            bottom,
            top,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TabBarPosition {
    Top,
    Bottom,
    Left,
    Right,
}

impl TabBarPosition {
    pub fn is_vertical(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    /// Computes `(bar_rect, content_rect)` for a terminal of `(cols, rows)` without outer padding.
    pub fn layout_rects(self, cols: u16, rows: u16, sidebar_width: u16) -> (Rect, Rect) {
        self.layout_rects_with_padding(cols, rows, sidebar_width, PaddingConfig::ZERO)
    }

    /// Computes `(bar_rect, content_rect)` for a terminal of `(cols, rows)` with outer viewport padding.
    /// Both server (`content_area`) and client (`Renderer`) use this so splits,
    /// borders, and hit regions stay aligned.
    pub fn layout_rects_with_padding(
        self,
        cols: u16,
        rows: u16,
        sidebar_width: u16,
        padding: PaddingConfig,
    ) -> (Rect, Rect) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let pad = padding.effective_for_size(cols, rows, self);
        let ix = pad.left;
        let iy = pad.top;
        let iw = cols.saturating_sub(pad.left.saturating_add(pad.right)).max(1);
        let ih = rows.saturating_sub(pad.top.saturating_add(pad.bottom)).max(1);
        match self {
            Self::Top => {
                let bar = Rect::new(ix, iy, iw, 1);
                let content_y = iy.saturating_add(1u16.min(ih.saturating_sub(1)));
                let content = Rect::new(ix, content_y, iw, ih.saturating_sub(1).max(1));
                (bar, content)
            }
            Self::Bottom => {
                let bar_y = iy.saturating_add(ih.saturating_sub(1));
                let bar = Rect::new(ix, bar_y, iw, 1);
                let content = Rect::new(ix, iy, iw, ih.saturating_sub(1).max(1));
                (bar, content)
            }
            Self::Left => {
                let max_bar = iw.saturating_sub(1).min(iw / 2);
                let bw = sidebar_width.clamp(8, 48).min(max_bar);
                let bar = Rect::new(ix, iy, bw, ih);
                let content = Rect::new(
                    ix.saturating_add(bw),
                    iy,
                    iw.saturating_sub(bw).max(1),
                    ih,
                );
                (bar, content)
            }
            Self::Right => {
                let max_bar = iw.saturating_sub(1).min(iw / 2);
                let bw = sidebar_width.clamp(8, 48).min(max_bar);
                let content_w = iw.saturating_sub(bw).max(1);
                let bar = Rect::new(ix.saturating_add(content_w), iy, iw.saturating_sub(content_w), ih);
                let content = Rect::new(ix, iy, content_w, ih);
                (bar, content)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NerdFontsMode {
    Auto,
    True,
    False,
}

impl Serialize for NerdFontsMode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            let s = match self {
                Self::Auto => "auto",
                Self::True => "true",
                Self::False => "false",
            };
            serializer.serialize_str(s)
        } else {
            let tag: u8 = match self {
                Self::Auto => 0,
                Self::True => 1,
                Self::False => 2,
            };
            serializer.serialize_u8(tag)
        }
    }
}

impl<'de> Deserialize<'de> for NerdFontsMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            struct HumanVisitor;
            impl<'de> serde::de::Visitor<'de> for HumanVisitor {
                type Value = NerdFontsMode;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a boolean or one of \"auto\", \"true\", \"false\"")
                }

                fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                    Ok(if v {
                        NerdFontsMode::True
                    } else {
                        NerdFontsMode::False
                    })
                }

                fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                    match v.trim().to_ascii_lowercase().as_str() {
                        "auto" => Ok(NerdFontsMode::Auto),
                        "true" => Ok(NerdFontsMode::True),
                        "false" => Ok(NerdFontsMode::False),
                        other => Err(E::invalid_value(serde::de::Unexpected::Str(other), &self)),
                    }
                }
            }
            deserializer.deserialize_any(HumanVisitor)
        } else {
            match u8::deserialize(deserializer)? {
                0 => Ok(NerdFontsMode::Auto),
                1 => Ok(NerdFontsMode::True),
                2 => Ok(NerdFontsMode::False),
                other => Err(serde::de::Error::invalid_value(
                    serde::de::Unexpected::Unsigned(other as u64),
                    &"0 (auto), 1 (true), or 2 (false)",
                )),
            }
        }
    }
}

/// One or more key combinations/chords bound to an action.
/// Accepts either a single string or a list of strings in TOML (`""` disables the binding).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyBindingList(pub Vec<String>);

impl KeyBindingList {
    pub fn single(s: &str) -> Self {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            Self(Vec::new())
        } else {
            Self(vec![trimmed.to_string()])
        }
    }

    pub fn from_slice(items: &[&str]) -> Self {
        Self(
            items
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
        )
    }

    pub fn empty() -> Self {
        Self(Vec::new())
    }

    pub fn as_slice(&self) -> &[String] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn primary(&self) -> &str {
        self.0.first().map(String::as_str).unwrap_or("")
    }
}

impl From<&str> for KeyBindingList {
    fn from(value: &str) -> Self {
        Self::single(value)
    }
}

impl From<String> for KeyBindingList {
    fn from(value: String) -> Self {
        Self::single(&value)
    }
}

impl From<Vec<String>> for KeyBindingList {
    fn from(values: Vec<String>) -> Self {
        Self(
            values
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
        )
    }
}

impl PartialEq<&str> for KeyBindingList {
    fn eq(&self, other: &&str) -> bool {
        if other.trim().is_empty() {
            self.0.is_empty()
        } else {
            self.0.len() == 1 && self.0[0] == *other
        }
    }
}

impl Serialize for KeyBindingList {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            match self.0.len() {
                0 => serializer.serialize_str(""),
                1 => serializer.serialize_str(&self.0[0]),
                _ => self.0.serialize(serializer),
            }
        } else {
            self.0.serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for KeyBindingList {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            struct HumanVisitor;
            impl<'de> serde::de::Visitor<'de> for HumanVisitor {
                type Value = KeyBindingList;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a key binding string or array of key binding strings")
                }

                fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                    Ok(KeyBindingList::single(v))
                }

                fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                    Ok(KeyBindingList::single(&v))
                }

                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Self::Value, A::Error> {
                    let mut out = Vec::new();
                    while let Some(item) = seq.next_element::<String>()? {
                        let trimmed = item.trim();
                        if !trimmed.is_empty() {
                            out.push(trimmed.to_string());
                        }
                    }
                    Ok(KeyBindingList(out))
                }
            }
            deserializer.deserialize_any(HumanVisitor)
        } else {
            let items = Vec::<String>::deserialize(deserializer)?;
            Ok(KeyBindingList(items))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrefixChordsConfig {
    pub last_tab: KeyBindingList,
    #[serde(alias = "recent_tabs", alias = "recent_tab_switcher")]
    pub quick_switcher: KeyBindingList,
    pub command_palette: KeyBindingList,
    pub key_bindings: KeyBindingList,
    pub search: KeyBindingList,
    pub new_tab: KeyBindingList,
    pub close_split_or_tab: KeyBindingList,
    pub split_horizontal: KeyBindingList,
    pub split_vertical: KeyBindingList,
    pub focus_left: KeyBindingList,
    pub focus_down: KeyBindingList,
    pub focus_up: KeyBindingList,
    pub focus_right: KeyBindingList,
    pub resize_left: KeyBindingList,
    pub resize_down: KeyBindingList,
    pub resize_up: KeyBindingList,
    pub resize_right: KeyBindingList,
    pub toggle_zoom: KeyBindingList,
    pub toggle_sync_typing: KeyBindingList,
    pub toggle_pin: KeyBindingList,
    pub save_favorite: KeyBindingList,
    pub archive_tab: KeyBindingList,
    pub archive_drawer: KeyBindingList,
    pub window_switcher: KeyBindingList,
    pub create_window: KeyBindingList,
    pub rename_window: KeyBindingList,
    pub delete_window: KeyBindingList,
    pub next_window: KeyBindingList,
    pub prev_window: KeyBindingList,
    pub rename_tab: KeyBindingList,
    pub next_tab: KeyBindingList,
    pub prev_tab: KeyBindingList,
    pub focus_first_tab: KeyBindingList,
    pub focus_last_tab_index: KeyBindingList,
    pub scrollback_mode: KeyBindingList,
    pub scrollback_page_up: KeyBindingList,
    pub detach: KeyBindingList,
    pub send_prefix: KeyBindingList,
    pub next_layout: KeyBindingList,
    pub join_pane: KeyBindingList,
    pub send_pane: KeyBindingList,
    pub break_pane: KeyBindingList,
    pub path_picker: KeyBindingList,
    pub copy_cwd: KeyBindingList,
    pub focus_last_split: KeyBindingList,
    pub move_tab_to_window: KeyBindingList,
}

impl Default for PrefixChordsConfig {
    fn default() -> Self {
        Self {
            last_tab: KeyBindingList::from_slice(&["tab"]),
            quick_switcher: KeyBindingList::from_slice(&["p"]),
            command_palette: KeyBindingList::from_slice(&[":", "space"]),
            key_bindings: KeyBindingList::from_slice(&["?"]),
            search: KeyBindingList::from_slice(&["/"]),
            new_tab: KeyBindingList::from_slice(&["c"]),
            close_split_or_tab: KeyBindingList::from_slice(&["x"]),
            split_horizontal: KeyBindingList::from_slice(&["\\"]),
            split_vertical: KeyBindingList::from_slice(&["-"]),
            focus_left: KeyBindingList::from_slice(&["h", "left"]),
            focus_down: KeyBindingList::from_slice(&["j", "down"]),
            focus_up: KeyBindingList::from_slice(&["k", "up"]),
            focus_right: KeyBindingList::from_slice(&["l", "right"]),
            resize_left: KeyBindingList::from_slice(&["H"]),
            resize_down: KeyBindingList::from_slice(&["J"]),
            resize_up: KeyBindingList::from_slice(&["K"]),
            resize_right: KeyBindingList::from_slice(&["L"]),
            toggle_zoom: KeyBindingList::from_slice(&["z"]),
            toggle_sync_typing: KeyBindingList::empty(),
            toggle_pin: KeyBindingList::from_slice(&["i"]),
            save_favorite: KeyBindingList::from_slice(&["*"]),
            archive_tab: KeyBindingList::from_slice(&["a"]),
            archive_drawer: KeyBindingList::from_slice(&["A"]),
            window_switcher: KeyBindingList::from_slice(&["w"]),
            create_window: KeyBindingList::from_slice(&["W"]),
            rename_window: KeyBindingList::from_slice(&["R"]),
            delete_window: KeyBindingList::from_slice(&["X"]),
            next_window: KeyBindingList::from_slice(&[")"]),
            prev_window: KeyBindingList::from_slice(&["("]),
            rename_tab: KeyBindingList::from_slice(&["r"]),
            next_tab: KeyBindingList::from_slice(&["]", "}"]),
            prev_tab: KeyBindingList::from_slice(&["{"]),
            focus_first_tab: KeyBindingList::empty(),
            focus_last_tab_index: KeyBindingList::from_slice(&["0"]),
            scrollback_mode: KeyBindingList::from_slice(&["["]),
            scrollback_page_up: KeyBindingList::from_slice(&["pageup"]),
            detach: KeyBindingList::from_slice(&["d"]),
            send_prefix: KeyBindingList::empty(),
            next_layout: KeyBindingList::from_slice(&["="]),
            join_pane: KeyBindingList::from_slice(&["@"]),
            send_pane: KeyBindingList::from_slice(&[">"]),
            break_pane: KeyBindingList::from_slice(&["!"]),
            path_picker: KeyBindingList::from_slice(&["f"]),
            copy_cwd: KeyBindingList::from_slice(&["Y"]),
            focus_last_split: KeyBindingList::from_slice(&[";"]),
            move_tab_to_window: KeyBindingList::from_slice(&["m"]),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeysConfig {
    pub prefix: KeyBindingList,
    #[serde(alias = "recent_tabs", alias = "recent_tab_switcher")]
    pub quick_switcher: KeyBindingList,
    pub command_palette: KeyBindingList,
    pub search: KeyBindingList,
    pub global_search: KeyBindingList,
    pub new_tab: KeyBindingList,
    pub prev_tab: KeyBindingList,
    pub next_tab: KeyBindingList,
    pub prev_window: KeyBindingList,
    pub next_window: KeyBindingList,
    pub last_window: KeyBindingList,
    pub settings: KeyBindingList,
    pub prefix_chords: PrefixChordsConfig,
}

impl Default for KeysConfig {
    fn default() -> Self {
        Self {
            prefix: KeyBindingList::single("ctrl+space"),
            quick_switcher: KeyBindingList::from_slice(&["cmd+p", "ctrl+tab"]),
            command_palette: KeyBindingList::single("shift+cmd+p"),
            search: KeyBindingList::single("cmd+f"),
            global_search: KeyBindingList::single("shift+cmd+f"),
            new_tab: KeyBindingList::single("cmd+t"),
            prev_tab: KeyBindingList::single("shift+left"),
            next_tab: KeyBindingList::single("shift+right"),
            prev_window: KeyBindingList::single("ctrl+shift+left"),
            next_window: KeyBindingList::single("ctrl+shift+right"),
            last_window: KeyBindingList::single("alt+tab"),
            settings: KeyBindingList::single("cmd+,"),
            prefix_chords: PrefixChordsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArchiveConfig {
    pub enabled: bool,
    pub idle_timeout: String,
    pub retention: String,
    pub scrollback_lines: usize,
}

impl Default for ArchiveConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            idle_timeout: "2h".to_string(),
            retention: "14d".to_string(),
            scrollback_lines: 10_000,
        }
    }
}

impl ArchiveConfig {
    /// Parses `idle_timeout` into seconds (defaults to 7200s on invalid duration),
    /// clamped to `1..=i64::MAX` so signed timestamp math never overflows.
    pub fn idle_timeout_secs(&self) -> u64 {
        humantime::parse_duration(self.idle_timeout.trim())
            .map(|d| d.as_secs().clamp(1, MAX_DURATION_SECS))
            .unwrap_or(7200)
    }

    /// Parses `retention` into optional seconds (`None` when `"never"`),
    /// clamped to `0..=i64::MAX` so signed timestamp math never overflows.
    pub fn retention_secs(&self) -> Option<u64> {
        let trimmed = self.retention.trim();
        if trimmed.eq_ignore_ascii_case("never") {
            return None;
        }
        Some(
            humantime::parse_duration(trimmed)
                .map(|d| d.as_secs().min(MAX_DURATION_SECS))
                .unwrap_or(14 * 24 * 3600),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistenceConfig {
    pub restore_on_reboot: bool,
    pub hydrate_strategy: HydrateStrategy,
}

impl Default for PersistenceConfig {
    fn default() -> Self {
        Self {
            restore_on_reboot: true,
            hydrate_strategy: HydrateStrategy::Lazy,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HydrateStrategy {
    Lazy,
    Eager,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShowUserMode {
    Never,
    Always,
    Auto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SshConfig {
    pub enabled: bool,
    pub show_user: ShowUserMode,
    pub show_jump_host: bool,
    pub index_ssh_config_in_switcher: bool,
    pub reconnect_prompt_on_reboot: bool,
    pub styles: Vec<SshStyleRule>,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            show_user: ShowUserMode::Auto,
            show_jump_host: false,
            index_ssh_config_in_switcher: true,
            reconnect_prompt_on_reboot: true,
            styles: vec![
                SshStyleRule {
                    pattern: "prod*".to_string(),
                    color: "red".to_string(),
                    icon: "⚠".to_string(),
                },
                SshStyleRule {
                    pattern: "staging*".to_string(),
                    color: "yellow".to_string(),
                    icon: "⇄".to_string(),
                },
            ],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshStyleRule {
    pub pattern: String,
    pub color: String,
    #[serde(default = "default_ssh_icon")]
    pub icon: String,
}

fn default_ssh_icon() -> String {
    "⇄".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_duration_parsing() {
        let cfg = Config::default();
        assert_eq!(cfg.theme, "obsidian");
        assert_eq!(cfg.tab_bar_position, TabBarPosition::Bottom);
        assert_eq!(cfg.tab_bar_width, DEFAULT_SIDEBAR_WIDTH);
        assert!(cfg.dim_inactive_splits);
        assert_eq!(cfg.archive.idle_timeout_secs(), 7200);
        assert_eq!(cfg.archive.retention_secs(), Some(14 * 86400));
        assert_eq!(cfg.ssh.styles.len(), 2);

        let partial: Config = toml::from_str(
            r#"
theme = "catppuccin-mocha"
tab_bar_position = "top"

[archive]
idle_timeout = "30m"
retention = "never"
"#,
        )
        .unwrap();
        assert_eq!(partial.theme, "catppuccin-mocha");
        assert_eq!(partial.tab_bar_position, TabBarPosition::Top);
        assert_eq!(partial.archive.idle_timeout_secs(), 1800);
        assert_eq!(partial.archive.retention_secs(), None);
        assert_eq!(partial.archive.scrollback_lines, 10_000);

        let alias_cfg: Config = toml::from_str(
            r#"
status_bar_position = "left"
status_bar_width = 20
"#,
        )
        .unwrap();
        assert_eq!(alias_cfg.tab_bar_position, TabBarPosition::Left);
        assert_eq!(alias_cfg.tab_bar_width, 20);

        let right_cfg: Config =
            toml::from_str("tab_bar_position = \"right\"\ndim_inactive_splits = false\n").unwrap();
        assert_eq!(right_cfg.tab_bar_position, TabBarPosition::Right);
        assert!(!right_cfg.dim_inactive_splits);
    }

    #[test]
    fn tab_bar_layout_rects_cover_all_positions_and_tiny_screens() {
        assert_eq!(
            TabBarPosition::Top.layout_rects(100, 30, 24),
            (Rect::new(0, 0, 100, 1), Rect::new(0, 1, 100, 29))
        );
        assert_eq!(
            TabBarPosition::Bottom.layout_rects(100, 30, 24),
            (Rect::new(0, 29, 100, 1), Rect::new(0, 0, 100, 29))
        );
        assert_eq!(
            TabBarPosition::Left.layout_rects(100, 30, 24),
            (Rect::new(0, 0, 24, 30), Rect::new(24, 0, 76, 30))
        );
        assert_eq!(
            TabBarPosition::Right.layout_rects(100, 30, 24),
            (Rect::new(76, 0, 24, 30), Rect::new(0, 0, 76, 30))
        );

        // Tiny terminal guarantees non-zero content rect and no underflow
        for pos in [
            TabBarPosition::Top,
            TabBarPosition::Bottom,
            TabBarPosition::Left,
            TabBarPosition::Right,
        ] {
            let (_bar, content) = pos.layout_rects(1, 1, 24);
            assert_eq!(content.width, 1);
            assert_eq!(content.height, 1);

            let (bar10, content10) = pos.layout_rects(10, 5, 24);
            assert!(content10.width >= 1 && content10.height >= 1);
            assert!(bar10.right() <= 10 && bar10.bottom() <= 5);
        }
    }

    #[test]
    fn nerd_fonts_accepts_booleans_and_strings() {
        let b_true: Config = toml::from_str("nerd_fonts = true\ntheme = \"minimal\"\n").unwrap();
        assert_eq!(b_true.nerd_fonts, NerdFontsMode::True);
        assert_eq!(b_true.theme, "minimal");

        let b_false: Config = toml::from_str("nerd_fonts = false\n").unwrap();
        assert_eq!(b_false.nerd_fonts, NerdFontsMode::False);

        let s_auto: Config = toml::from_str("nerd_fonts = \"auto\"\n").unwrap();
        assert_eq!(s_auto.nerd_fonts, NerdFontsMode::Auto);

        let s_true: Config = toml::from_str("nerd_fonts = \"true\"\n").unwrap();
        assert_eq!(s_true.nerd_fonts, NerdFontsMode::True);

        let s_false: Config = toml::from_str("nerd_fonts = \"false\"\n").unwrap();
        assert_eq!(s_false.nerd_fonts, NerdFontsMode::False);

        assert!(toml::from_str::<Config>("nerd_fonts = \"maybe\"\n").is_err());
    }

    #[test]
    fn duration_trimming_clamping_and_load_checked() {
        let cfg: Config = toml::from_str(
            r#"
[archive]
idle_timeout = "  0s  "
retention = "999999999999y"
"#,
        )
        .unwrap();
        assert_eq!(cfg.archive.idle_timeout_secs(), 1);
        assert!(cfg.archive.retention_secs().unwrap() <= i64::MAX as u64);

        let dir = std::env::temp_dir().join(format!("termul-cfg-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("config.toml");
        std::fs::write(&bad, "theme = [invalid").unwrap();
        assert!(matches!(Config::load_checked(&bad), Err(ConfigError::Parse(_))));
        assert_eq!(Config::load_from_path(&bad), Config::default());

        let missing = dir.join("missing.toml");
        assert!(matches!(Config::load_checked(&missing), Err(ConfigError::Io(_))));
        assert_eq!(Config::load_from_path(&missing), Config::default());

        // Round-trip save_to_path and new key defaults
        let mut custom = Config::default();
        assert_eq!(custom.keys.last_window, "alt+tab");
        assert_eq!(custom.keys.settings, "cmd+,");
        custom.theme = "rose-pine".to_string();
        custom.tab_bar_position = TabBarPosition::Left;
        let saved = dir.join("nested").join("config.toml");
        custom.save_to_path(&saved).unwrap();
        let reloaded = Config::load_checked(&saved).unwrap();
        assert_eq!(reloaded, custom);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_binding_list_and_new_tmux_config_options() {
        let cfg: Config = toml::from_str(
            r#"
default_shell = "/usr/local/bin/fish"
set_titles = true
use_pane_title = true
vim_navigator = true
repeat_timeout_ms = 450

[keys]
prefix = "ctrl+a"
prev_tab = ["shift+left", "alt+H"]
next_tab = ["shift+right", "alt+L"]
last_window = ""

[keys.prefix_chords]
next_layout = "space"
join_pane = ["j", "@"]
send_pane = "s"
focus_first_tab = "0"
focus_last_tab_index = "9"
send_prefix = "ctrl+a"
"#,
        )
        .unwrap();

        assert_eq!(cfg.default_shell.as_deref(), Some("/usr/local/bin/fish"));
        assert!(cfg.set_titles);
        assert!(cfg.use_pane_title);
        assert!(cfg.vim_navigator);
        assert_eq!(cfg.repeat_timeout_ms, 450);

        assert_eq!(cfg.keys.prefix, "ctrl+a");
        assert_eq!(cfg.keys.prev_tab.as_slice(), &["shift+left", "alt+H"]);
        assert_eq!(cfg.keys.next_tab.as_slice(), &["shift+right", "alt+L"]);
        assert!(cfg.keys.last_window.is_empty());

        assert_eq!(cfg.keys.prefix_chords.next_layout, "space");
        assert_eq!(cfg.keys.prefix_chords.join_pane.as_slice(), &["j", "@"]);
        assert_eq!(cfg.keys.prefix_chords.send_pane, "s");
        assert_eq!(cfg.keys.prefix_chords.focus_first_tab, "0");
        assert_eq!(cfg.keys.prefix_chords.focus_last_tab_index, "9");
        assert_eq!(cfg.keys.prefix_chords.send_prefix, "ctrl+a");
        // Unspecified chords retain defaults
        assert_eq!(cfg.keys.prefix_chords.new_tab, "c");
        assert_eq!(cfg.keys.prefix_chords.split_horizontal.as_slice(), &["\\"]);
        assert_eq!(cfg.keys.prefix_chords.split_vertical.as_slice(), &["-"]);
        assert_eq!(cfg.keys.prefix_chords.move_tab_to_window, "m");
        assert!(Config::default().confirm_paste_newlines);
        let no_confirm: Config = toml::from_str("confirm_paste_newlines = false\n").unwrap();
        assert!(!no_confirm.confirm_paste_newlines);

        let custom_move: Config = toml::from_str(
            r#"
[keys.prefix_chords]
move_tab_to_window = "M"
"#,
        )
        .unwrap();
        assert_eq!(custom_move.keys.prefix_chords.move_tab_to_window, "M");

        // Default quick_switcher binds both cmd+p and ctrl+tab, and accepts aliases
        let def = Config::default();
        assert_eq!(def.keys.quick_switcher.as_slice(), &["cmd+p", "ctrl+tab"]);
        let alias_recent_tabs: Config = toml::from_str(
            r#"
[keys]
recent_tabs = "ctrl+tab"
"#,
        )
        .unwrap();
        assert_eq!(alias_recent_tabs.keys.quick_switcher.as_slice(), &["ctrl+tab"]);
        let alias_recent_switcher: Config = toml::from_str(
            r#"
[keys]
recent_tab_switcher = ["cmd+p", "alt+grave"]
"#,
        )
        .unwrap();
        assert_eq!(
            alias_recent_switcher.keys.quick_switcher.as_slice(),
            &["cmd+p", "alt+grave"]
        );

        // TOML round-trip
        let dir = std::env::temp_dir().join(format!("termul-cfg-keys-{}", uuid::Uuid::new_v4()));
        let saved = dir.join("config.toml");
        cfg.save_to_path(&saved).unwrap();
        let reloaded = Config::load_checked(&saved).unwrap();
        assert_eq!(reloaded, cfg);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn padding_config_defaults_clamping_layout_and_toml_roundtrip() {
        let def = Config::default();
        assert_eq!(
            def.padding,
            PaddingConfig {
                left: 1,
                right: 1,
                bottom: 1,
                top: 0,
            }
        );

        // Default layout rects for all 4 tab bar positions on 100x30
        assert_eq!(
            def.layout_rects(100, 30),
            (Rect::new(1, 28, 98, 1), Rect::new(1, 0, 98, 28))
        );
        let top_cfg = Config {
            tab_bar_position: TabBarPosition::Top,
            ..def.clone()
        };
        assert_eq!(
            top_cfg.layout_rects(100, 30),
            (Rect::new(1, 0, 98, 1), Rect::new(1, 1, 98, 28))
        );
        let left_cfg = Config {
            tab_bar_position: TabBarPosition::Left,
            ..def.clone()
        };
        assert_eq!(
            left_cfg.layout_rects(100, 30),
            (Rect::new(1, 0, 24, 29), Rect::new(25, 0, 74, 29))
        );
        let right_cfg = Config {
            tab_bar_position: TabBarPosition::Right,
            ..def.clone()
        };
        assert_eq!(
            right_cfg.layout_rects(100, 30),
            (Rect::new(75, 0, 24, 29), Rect::new(1, 0, 74, 29))
        );

        // Zero padding matches unpadded layout_rects
        let zero_cfg = Config {
            padding: PaddingConfig::ZERO,
            ..def.clone()
        };
        assert_eq!(
            zero_cfg.layout_rects(100, 30),
            (Rect::new(0, 29, 100, 1), Rect::new(0, 0, 100, 29))
        );

        // Asymmetric [padding] TOML overrides & clamping at MAX_PADDING (8)
        let custom: Config = toml::from_str(
            r#"
[padding]
left = 3
right = 20
bottom = 2
top = 1
"#,
        )
        .unwrap();
        assert_eq!(
            custom.padding.clamped(),
            PaddingConfig {
                left: 3,
                right: 8,
                bottom: 2,
                top: 1,
            }
        );

        let dir = std::env::temp_dir().join(format!("termul-cfg-pad-{}", uuid::Uuid::new_v4()));
        let saved = dir.join("config.toml");
        custom.save_to_path(&saved).unwrap();
        let reloaded = Config::load_checked(&saved).unwrap();
        assert_eq!(reloaded.padding, custom.padding);
        let _ = std::fs::remove_dir_all(&dir);

        // Tiny screen clamping collapses padding safely and preserves non-zero dimensions
        for &(cols, rows) in &[(1u16, 1u16), (10, 5), (12, 6), (17, 8), (25, 7)] {
            for pos in [
                TabBarPosition::Bottom,
                TabBarPosition::Top,
                TabBarPosition::Left,
                TabBarPosition::Right,
            ] {
                let c = Config {
                    tab_bar_position: pos,
                    padding: PaddingConfig {
                        left: 4,
                        right: 4,
                        bottom: 3,
                        top: 2,
                    },
                    ..Config::default()
                };
                let eff = c.effective_padding(cols, rows);
                assert!(eff.left + eff.right < cols || cols <= 1);
                assert!(eff.top + eff.bottom < rows || rows <= 1);
                let (bar, content) = c.layout_rects(cols, rows);
                assert!(content.width >= 1 && content.height >= 1);
                assert!(content.right() <= cols && content.bottom() <= rows);
                assert!(bar.right() <= cols && bar.bottom() <= rows);
            }
        }
    }
}
