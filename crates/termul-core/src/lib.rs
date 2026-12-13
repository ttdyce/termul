pub mod bsp;
pub mod config;
pub mod model;
pub mod naming;
pub mod paths;
pub mod ssh;
pub mod theme;

pub use bsp::{BorderSegment, Rect, RemoveResult};
pub use config::{
    ArchiveConfig, Config, ConfigError, HydrateStrategy, KeysConfig, NerdFontsMode,
    PersistenceConfig, ShowUserMode, SshConfig, SshStyleRule, TabBarPosition,
};
pub use model::{
    now_unix_secs, Axis, BlueprintNode, Direction, FavoriteBlueprint, FavoriteId, PtyId, SplitId,
    SplitLeaf, SplitNode, SshContext, Tab, TabId, TabLifecycle, Window, WindowId,
};
pub use naming::{compute_tab_title, is_shell_process};
pub use paths::{
    config_path, db_path, pid_path, pid_path_for_socket, socket_path, socket_path_within_limit,
};
pub use ssh::{
    glob_match, load_ssh_config_hosts_from_path, load_user_ssh_config_hosts, parse_ssh_argv,
    parse_ssh_config_hosts,
};
pub use theme::{Rgb, Theme, ThemeColor};
