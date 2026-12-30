#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::disallowed_methods, clippy::disallowed_types)
)]

pub mod bsp;
pub mod config;
pub mod model;
pub mod naming;
pub mod ssh;
pub mod theme;

pub use bsp::{BorderSegment, ExtractResult, Rect, RemoveResult};
pub use config::{
    ArchiveConfig, Config, ConfigError, HydrateStrategy, KeyBindingList, KeysConfig, NerdFontsMode,
    PaddingConfig, PersistenceConfig, PrefixChordsConfig, ShowUserMode, SshConfig, SshStyleRule,
    TabBarPosition,
};
pub use model::{
    now_unix_secs, Axis, BlueprintNode, Direction, FavoriteBlueprint, FavoriteId, LayoutPreset,
    PtyId, SplitId, SplitLeaf, SplitNode, SshContext, Tab, TabId, TabLifecycle, Window, WindowId,
};
pub use naming::{compute_tab_title, compute_tab_title_with_options, is_shell_process, is_vim_process};
pub use ssh::{glob_match, parse_ssh_argv, parse_ssh_config_hosts};
pub use theme::{Rgb, Theme, ThemeColor};
