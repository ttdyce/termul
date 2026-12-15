use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// Returns the current Unix timestamp in seconds.
pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

macro_rules! define_id {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        pub struct $name(pub String);

        impl $name {
            /// Generates a new random UUIDv4 identifier.
            pub fn new() -> Self {
                Self(Uuid::new_v4().to_string())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_string())
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    };
}

define_id!(WindowId);
define_id!(TabId);
define_id!(SplitId);
define_id!(FavoriteId);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PtyId(pub u64);

/// Top-level workspace containing an ordered list of tabs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    pub id: WindowId,
    pub name: String,
    pub active_tab: TabId,
    /// Pinned tabs are always sorted to the prefix.
    pub tabs: Vec<TabId>,
}

impl Window {
    /// Re-orders `self.tabs` so all pinned tabs sit at the left prefix while
    /// preserving the relative order within pinned and unpinned groups.
    pub fn enforce_pinned_prefix(&mut self, is_pinned: impl Fn(&TabId) -> bool) {
        let mut pinned = Vec::with_capacity(self.tabs.len());
        let mut unpinned = Vec::with_capacity(self.tabs.len());
        for tab_id in self.tabs.drain(..) {
            if is_pinned(&tab_id) {
                pinned.push(tab_id);
            } else {
                unpinned.push(tab_id);
            }
        }
        self.tabs.extend(pinned);
        self.tabs.extend(unpinned);
    }
}

/// A focused task inside a Window, backed by a BSP tree of splits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

impl Tab {
    pub fn is_archived(&self) -> bool {
        !matches!(self.lifecycle, TabLifecycle::Active)
    }

    pub fn archived_at(&self) -> Option<i64> {
        match self.lifecycle {
            TabLifecycle::Active => None,
            TabLifecycle::WarmArchived { archived_at }
            | TabLifecycle::ColdArchived { archived_at } => Some(archived_at),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TabLifecycle {
    Active,
    WarmArchived { archived_at: i64 },
    ColdArchived { archived_at: i64 },
}

/// Split layout axis for a BSP branch.
/// - `Horizontal`: children are laid out side-by-side (left | right) with a vertical divider.
/// - `Vertical`: children are stacked top-to-bottom (top / bottom) with a horizontal divider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Axis {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

/// Predefined split layout arrangements for a tab's BSP tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LayoutPreset {
    EvenHorizontal,
    EvenVertical,
    MainHorizontal,
    MainVertical,
    Tiled,
}

impl LayoutPreset {
    pub const ALL: &'static [LayoutPreset] = &[
        Self::EvenHorizontal,
        Self::EvenVertical,
        Self::MainHorizontal,
        Self::MainVertical,
        Self::Tiled,
    ];

    /// Advances to the next layout preset in cycle order.
    pub fn next(self) -> Self {
        match self {
            Self::EvenHorizontal => Self::EvenVertical,
            Self::EvenVertical => Self::MainHorizontal,
            Self::MainHorizontal => Self::MainVertical,
            Self::MainVertical => Self::Tiled,
            Self::Tiled => Self::EvenHorizontal,
        }
    }

    /// Returns the human-readable kebab-case name of this layout preset.
    pub fn label(self) -> &'static str {
        match self {
            Self::EvenHorizontal => "even-horizontal",
            Self::EvenVertical => "even-vertical",
            Self::MainHorizontal => "main-horizontal",
            Self::MainVertical => "main-vertical",
            Self::Tiled => "tiled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
pub enum SplitNode {
    Branch {
        axis: Axis,
        ratio: f32,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
    Leaf(SplitLeaf),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitLeaf {
    pub id: SplitId,
    pub cwd: PathBuf,
    pub process_name: String,
    pub ssh: Option<SshContext>,
    pub pty_id: Option<PtyId>,
    /// Set on post-reboot SSH hydrate so the user presses Enter to reconnect explicitly.
    pub pending_reconnect_cmd: Option<Vec<String>>,
    /// Latest title emitted by the inner application via OSC 0/2.
    #[serde(default)]
    pub pane_title: Option<String>,
}

impl SplitLeaf {
    pub fn new(id: SplitId, cwd: PathBuf) -> Self {
        Self {
            id,
            cwd,
            process_name: String::new(),
            ssh: None,
            pty_id: None,
            pending_reconnect_cmd: None,
            pane_title: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshContext {
    /// Exact local `ssh [name]` alias.
    pub alias: String,
    pub user: Option<String>,
    pub jump_host: Option<String>,
    pub raw_command: Vec<String>,
}

/// A saved reusable multi-split layout blueprint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FavoriteBlueprint {
    pub id: FavoriteId,
    pub name: String,
    pub layout: BlueprintNode,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum BlueprintNode {
    Branch {
        axis: Axis,
        ratio: f32,
        first: Box<BlueprintNode>,
        second: Box<BlueprintNode>,
    },
    Leaf {
        cwd: PathBuf,
        startup_cmd: Option<Vec<String>>,
    },
}

pub type SplitStartup = (SplitId, Option<Vec<String>>);

impl BlueprintNode {
    /// Captures a live `SplitNode` BSP tree into a reusable `BlueprintNode`.
    pub fn from_split_node(node: &SplitNode) -> Self {
        match node {
            SplitNode::Branch {
                axis,
                ratio,
                first,
                second,
            } => Self::Branch {
                axis: *axis,
                ratio: crate::bsp::sanitize_ratio(*ratio),
                first: Box::new(Self::from_split_node(first)),
                second: Box::new(Self::from_split_node(second)),
            },
            SplitNode::Leaf(leaf) => Self::Leaf {
                cwd: leaf.cwd.clone(),
                startup_cmd: leaf
                    .ssh
                    .as_ref()
                    .map(|s| s.raw_command.clone())
                    .or_else(|| leaf.pending_reconnect_cmd.clone()),
            },
        }
    }

    /// Instantiates a blueprint into a fresh `SplitNode` tree with new `SplitId`s
    /// and returns each split's optional startup command.
    pub fn instantiate(&self) -> (SplitNode, Vec<SplitStartup>) {
        let mut startups = Vec::new();
        let node = self.instantiate_inner(&mut startups);
        (node, startups)
    }

    fn instantiate_inner(&self, startups: &mut Vec<SplitStartup>) -> SplitNode {
        match self {
            BlueprintNode::Branch {
                axis,
                ratio,
                first,
                second,
            } => SplitNode::Branch {
                axis: *axis,
                ratio: crate::bsp::sanitize_ratio(*ratio),
                first: Box::new(first.instantiate_inner(startups)),
                second: Box::new(second.instantiate_inner(startups)),
            },
            BlueprintNode::Leaf { cwd, startup_cmd } => {
                let id = SplitId::new();
                startups.push((id.clone(), startup_cmd.clone()));
                SplitNode::Leaf(SplitLeaf::new(id, cwd.clone()))
            }
        }
    }
}
