use crate::Rect;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::Path;
use tracing::warn;

const MAX_DURATION_SECS: u64 = i64::MAX as u64;
pub const DEFAULT_SIDEBAR_WIDTH: u16 = 24;

fn default_tab_bar_width() -> u16 {
    DEFAULT_SIDEBAR_WIDTH
}

fn default_dim_inactive_splits() -> bool {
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

    /// Computes `(bar_rect, content_rect)` for a terminal of `(cols, rows)`.
    /// Both server (`content_area`) and client (`Renderer`) use this so splits,
    /// borders, and hit regions stay aligned.
    pub fn layout_rects(self, cols: u16, rows: u16, sidebar_width: u16) -> (Rect, Rect) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        match self {
            Self::Top => {
                let bar = Rect::new(0, 0, cols, 1);
                let content_y = 1u16.min(rows.saturating_sub(1));
                let content = Rect::new(0, content_y, cols, rows.saturating_sub(1).max(1));
                (bar, content)
            }
            Self::Bottom => {
                let bar_y = rows.saturating_sub(1);
                let bar = Rect::new(0, bar_y, cols, 1);
                let content = Rect::new(0, 0, cols, rows.saturating_sub(1).max(1));
                (bar, content)
            }
            Self::Left => {
                let max_bar = cols.saturating_sub(1).min(cols / 2);
                let bw = sidebar_width.clamp(8, 48).min(max_bar);
                let bar = Rect::new(0, 0, bw, rows);
                let content = Rect::new(bw, 0, cols.saturating_sub(bw).max(1), rows);
                (bar, content)
            }
            Self::Right => {
                let max_bar = cols.saturating_sub(1).min(cols / 2);
                let bw = sidebar_width.clamp(8, 48).min(max_bar);
                let content_w = cols.saturating_sub(bw).max(1);
                let bar = Rect::new(content_w, 0, cols.saturating_sub(content_w), rows);
                let content = Rect::new(0, 0, content_w, rows);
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeysConfig {
    pub prefix: String,
    pub quick_switcher: String,
    pub command_palette: String,
    pub search: String,
    pub prev_tab: String,
    pub next_tab: String,
    pub prev_window: String,
    pub next_window: String,
    pub last_window: String,
    pub settings: String,
}

impl Default for KeysConfig {
    fn default() -> Self {
        Self {
            prefix: "ctrl+space".to_string(),
            quick_switcher: "cmd+p".to_string(),
            command_palette: "shift+cmd+p".to_string(),
            search: "cmd+f".to_string(),
            prev_tab: "shift+left".to_string(),
            next_tab: "shift+right".to_string(),
            prev_window: "ctrl+shift+left".to_string(),
            next_window: "ctrl+shift+right".to_string(),
            last_window: "alt+tab".to_string(),
            settings: "cmd+,".to_string(),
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
}
