#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::disallowed_methods, clippy::disallowed_types)
)]

pub mod framing;

use serde::{Deserialize, Serialize};
use termul_core::{
    Axis, BorderSegment, Config, Direction, FavoriteId, LayoutPreset, Rect, SplitId, SshContext,
    TabBarPosition, TabId, WindowId,
};

pub const PROTOCOL_VERSION: u16 = 15;

pub const FLAG_BOLD: u16 = 1 << 0;
pub const FLAG_ITALIC: u16 = 1 << 1;
pub const FLAG_UNDERLINE: u16 = 1 << 2;
pub const FLAG_DIM: u16 = 1 << 3;
pub const FLAG_INVERSE: u16 = 1 << 4;
pub const FLAG_STRIKETHROUGH: u16 = 1 << 5;
pub const FLAG_WIDE_CHAR: u16 = 1 << 6;
pub const FLAG_WIDE_CHAR_SPACER: u16 = 1 << 7;
pub const FLAG_SELECTED: u16 = 1 << 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SearchMode {
    #[default]
    Plain,
    Regex,
    Preset(SearchPreset),
}

impl SearchMode {
    pub fn next_cycle(self) -> Self {
        match self {
            Self::Plain => Self::Regex,
            Self::Regex => Self::Preset(SearchPreset::Url),
            Self::Preset(SearchPreset::Url) => Self::Preset(SearchPreset::FilePath),
            Self::Preset(SearchPreset::FilePath) => Self::Preset(SearchPreset::GitHash),
            Self::Preset(SearchPreset::GitHash) => Self::Preset(SearchPreset::IpAddress),
            Self::Preset(SearchPreset::IpAddress) => Self::Preset(SearchPreset::Digit),
            Self::Preset(SearchPreset::Digit) => Self::Plain,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Plain => "text",
            Self::Regex => "regex",
            Self::Preset(p) => p.label(),
        }
    }

    pub fn short_badge(self) -> Option<&'static str> {
        match self {
            Self::Plain => None,
            Self::Regex => Some(".*"),
            Self::Preset(p) => Some(p.short_badge()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearchPreset {
    Url,
    FilePath,
    GitHash,
    IpAddress,
    Digit,
}

impl SearchPreset {
    pub fn label(self) -> &'static str {
        match self {
            Self::Url => "URLs",
            Self::FilePath => "file paths",
            Self::GitHash => "git hashes",
            Self::IpAddress => "IPs",
            Self::Digit => "numbers",
        }
    }

    pub fn short_badge(self) -> &'static str {
        match self {
            Self::Url => "URL",
            Self::FilePath => "PATH",
            Self::GitHash => "SHA",
            Self::IpAddress => "IP",
            Self::Digit => "NUM",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExtractedItemKind {
    FilePath,
    Url,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedItem {
    pub kind: ExtractedItemKind,
    pub display: String,
    pub target: String,
    pub line: Option<u32>,
    pub exists: bool,
    pub context: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClientMsg {
    Hello {
        protocol_version: u16,
        cols: u16,
        rows: u16,
        window: Option<String>,
        create_if_missing: bool,
    },
    OneShot {
        action: CommandAction,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    InputBytes {
        split_id: SplitId,
        bytes: Vec<u8>,
    },
    Paste {
        split_id: SplitId,
        text: String,
    },
    Action(CommandAction),
    SearchScrollback {
        split_id: SplitId,
        query: String,
        mode: SearchMode,
    },
    SearchVisibleSplits {
        query: String,
        mode: SearchMode,
    },
    GlobalSearch {
        query: String,
    },
    ExtractPaneItems {
        split_id: SplitId,
    },
    ScrollViewport {
        split_id: SplitId,
        delta: i32,
    },
    Scrollback {
        split_id: SplitId,
        action: ScrollbackAction,
    },
    CopySelection {
        split_id: SplitId,
        start_col: u16,
        start_row: i32,
        end_col: u16,
        end_row: i32,
    },
    QueryStatus,
    Detach,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScrollbackMotion {
    Up,
    Down,
    Left,
    Right,
    LineStart,
    FirstNonBlank,
    LineEnd,
    ScreenTop,
    ScreenMiddle,
    ScreenBottom,
    WordForward,
    WordBackward,
    WordEnd,
    BigWordForward,
    BigWordBackward,
    BigWordEnd,
    ParagraphUp,
    ParagraphDown,
    MatchingBracket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CharFindKind {
    Forward,
    Backward,
    TillForward,
    TillBackward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScrollbackSelectionKind {
    Char,
    Line,
    Block,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScrollbackAction {
    Enter { scroll_page_up: bool },
    Exit,
    Motion { motion: ScrollbackMotion, count: u32 },
    ScrollPages(i32),
    ScrollHalfPages(i32),
    ScrollViewportLines(i32),
    GotoHistoryTop,
    GotoHistoryBottom,
    GotoHistoryLine(u32),
    GotoPoint { line_offset: i32, col: u16 },
    GotoViewportPos { col: u16, row: u16 },
    FindChar { kind: CharFindKind, ch: char, count: u32 },
    ToggleSelection(ScrollbackSelectionKind),
    ClearSelection,
    SwapSelectionAnchor,
    YankSelection,
    YankLine,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CommandAction {
    NewTab {
        title: Option<String>,
        cmd: Option<Vec<String>>,
    },
    CloseSplitOrTab {
        force: bool,
    },
    FocusTab(TabId),
    ReorderTab {
        tab_id: TabId,
        target_index: usize,
    },
    RenameTab {
        tab_id: TabId,
        title: Option<String>,
    },
    Split(Axis),
    FocusSplit(SplitId),
    FocusDirection(Direction),
    FocusLastSplit,
    ResizeSplit {
        dir: Direction,
        delta: f32,
    },
    SetBranchRatio {
        path: Vec<bool>,
        ratio: f32,
    },
    JoinPane {
        source_tab: TabId,
        source_split: Option<SplitId>,
        axis: Axis,
    },
    SendPane {
        target_tab: TabId,
        axis: Axis,
    },
    BreakPane,
    NextLayout,
    ApplyLayout(LayoutPreset),
    ToggleZoom,
    ToggleSyncTyping,
    TogglePin(Option<TabId>),
    PinAllTabs,
    FocusLastTab,
    SaveFavorite {
        tab_id: Option<TabId>,
        name: String,
    },
    SpawnFavorite(FavoriteId),
    RenameFavorite {
        favorite_id: FavoriteId,
        new_name: String,
    },
    DeleteFavorite(FavoriteId),
    ArchiveTab(Option<TabId>),
    RestoreTab(TabId),
    DeleteArchivedTab(TabId),
    SwitchOrCreateWindow(String),
    CreateWindow {
        name: String,
    },
    SwitchWindow(String),
    SwitchLastWindow,
    MoveTabToWindow {
        tab_id: Option<TabId>,
        target_window: String,
        follow: bool,
    },
    RenameWindow {
        window: Option<String>,
        new_name: String,
    },
    DeleteWindow {
        window: Option<String>,
        force: bool,
    },
    LaunchSsh {
        alias: String,
    },
    TriggerReconnect(SplitId),
    ScrollToLine {
        split_id: SplitId,
        line_offset: i32,
    },
    SetTabBarPosition(TabBarPosition),
    UpdateConfig(Box<Config>),
    OpenConfigFile,
    OpenPathInEditor {
        path: String,
        line: Option<u32>,
    },
    ReloadConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ServerMsg {
    Welcome {
        window_id: WindowId,
        config: Box<Config>,
        state: Box<UiSnapshot>,
    },
    StateDelta(Box<UiSnapshot>),
    GridDamage {
        split_id: SplitId,
        cursor: CursorState,
        dirty_cells: Vec<DirtyCell>,
        display_offset: u32,
        history_size: u32,
        clear_first: bool,
    },
    ActionAck {
        ok: bool,
        error: Option<String>,
    },
    VersionMismatch {
        server_version: u16,
        client_version: u16,
    },
    SearchResults {
        split_id: SplitId,
        matches: Vec<SearchHit>,
        error: Option<String>,
    },
    VisibleSplitsSearchResults {
        query: String,
        mode: SearchMode,
        results: Vec<(SplitId, Vec<SearchHit>)>,
        error: Option<String>,
    },
    GlobalSearchResults {
        query: String,
        hits: Vec<GlobalSearchHit>,
    },
    ExtractedItems {
        split_id: SplitId,
        items: Vec<ExtractedItem>,
    },
    ClipboardText {
        text: String,
    },
    ConfigUpdated {
        config: Box<Config>,
        ssh_hosts: Vec<String>,
    },
    StatusDump(Box<UiSnapshot>),
    Notification {
        level: NoticeLevel,
        text: String,
    },
    Detached,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorShape {
    Block,
    Underline,
    Beam,
    Hidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorState {
    pub col: u16,
    pub row: u16,
    pub shape: CursorShape,
    pub visible: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CellColor {
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyCell {
    pub col: u16,
    pub row: u16,
    pub ch: char,
    pub fg: CellColor,
    pub bg: CellColor,
    pub flags: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    /// 0 = top of current viewport when display_offset == 0; negative = history lines above top.
    pub line_offset: i32,
    pub start_col: u16,
    pub end_col: u16,
    pub preview: String,
    pub matched_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalSearchHit {
    pub window_id: WindowId,
    pub window_name: String,
    pub tab_id: TabId,
    pub tab_index: usize,
    pub tab_title: String,
    pub split_id: SplitId,
    pub split_index: usize,
    pub split_count: usize,
    pub is_current_window: bool,
    pub row: u16,
    pub start_col: u16,
    pub end_col: u16,
    pub preview: String,
    pub matched_text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiSnapshot {
    pub window_id: WindowId,
    pub window_name: String,
    pub windows: Vec<WindowSummary>,
    pub active_tab: TabId,
    pub tabs: Vec<TabSummary>,
    pub focused_split: SplitId,
    pub zoomed: bool,
    #[serde(default)]
    pub sync_typing: bool,
    pub splits: Vec<SplitLayoutInfo>,
    pub borders: Vec<BorderSegment>,
    pub focused_ssh: Option<SshContext>,
    pub archive_count: usize,
    pub archived_tabs: Vec<ArchivedTabSummary>,
    pub favorites: Vec<FavoriteSummary>,
    pub ssh_hosts: Vec<String>,
    #[serde(default)]
    pub recent_tabs: Vec<TabId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PreviewNode {
    Branch {
        axis: Axis,
        ratio: f32,
        first: Box<PreviewNode>,
        second: Box<PreviewNode>,
    },
    Leaf {
        label: String,
        cwd: String,
        ssh_alias: Option<String>,
        focused: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowSummary {
    pub id: WindowId,
    pub name: String,
    pub tab_count: usize,
    pub is_current: bool,
    #[serde(default)]
    pub tabs: Vec<TabSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabSummary {
    pub id: TabId,
    pub title: String,
    pub pinned: bool,
    pub is_favorite: bool,
    pub split_count: usize,
    pub is_active: bool,
    pub preview: Option<PreviewNode>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArchivedTabSummary {
    pub id: TabId,
    pub window_id: WindowId,
    pub window_name: String,
    pub title: String,
    pub warm: bool,
    pub archived_at: i64,
    pub status_label: String,
    pub ssh_alias: Option<String>,
    pub split_count: usize,
    pub preview: Option<PreviewNode>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FavoriteSummary {
    pub id: FavoriteId,
    pub name: String,
    pub split_count: usize,
    pub preview: Option<PreviewNode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MouseMode {
    #[default]
    None,
    Normal,
    Sgr,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitLayoutInfo {
    pub id: SplitId,
    pub rect: Rect,
    pub focused: bool,
    pub cwd: String,
    pub process_name: String,
    pub ssh: Option<SshContext>,
    pub pending_reconnect_cmd: Option<Vec<String>>,
    pub mouse_mode: MouseMode,
    pub pane_title: Option<String>,
}
