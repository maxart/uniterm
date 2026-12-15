//! Input, navigation and shared actions on the attach protocol.

use crate::{FileSort, PaneId, ProjectId};
use serde::{Deserialize, Serialize};

/// Which notification a chime announces; the two are meant to be told apart
/// by ear.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum ChimeKind {
    /// An agent finished and went idle.
    Done,
    /// An agent needs a human: a permission or a question.
    Attention,
}

/// The kinds of mouse event the client forwards (others are ignored).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum MouseKind {
    /// Motion with no button held (hover).
    Hover,
    /// Left-button press.
    Click,
    /// Right-button press. Uniterm normally consumes this for context menus;
    /// `pane-right-click` may route it to an opted-in child application.
    RightClick,
    /// Left-button release (apps that asked for mouse need press+release pairs).
    Release,
    /// Motion with the left button held (forwarded to apps tracking drags).
    Drag,
    /// Scroll wheel: scrollback/copy-mode on the main screen, arrow-key
    /// emulation for alt-screen apps, a forwarded report for mouse-mode apps.
    WheelUp,
    WheelDown,
    /// Horizontal wheel events retain their axis for tab scrolling and apps.
    WheelLeft,
    WheelRight,
}

/// Existing dropdown requested from server-rendered chrome.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum ChromeMenu {
    Tabs,
    Agents,
    Workspace,
    /// Context menu for empty space in the Projects rail.
    Projects,
    /// Context menu for one server-resolved Project card.
    Project(ProjectId),
}

/// A direct action from an always-visible server-rendered chrome control.
///
/// Unlike [`ChromeMenu`], these controls do not open an intermediate dropdown.
/// The attach client owns the resulting local surface, so the server sends the
/// semantic action instead of trying to synthesize client input.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum ChromeAction {
    NewTask,
    Tasks,
    Config,
}

/// The built-in multiplexer commands a prefix key can trigger. The full command
/// language and rebindable keys arrive in M4 (`docs/10`); these are the M3 verbs
/// so splits, focus, zoom, and windows are drivable now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    Split(SplitAxis),
    Focus(FocusDir),
    ZoomToggle,
    KillPane,
    NewWindow,
    NextWindow,
    PrevWindow,
    /// Select a window by 0-based index (prefix + digit).
    SelectWindow(u8),
    /// Close the active window and every pane in it (close tab).
    KillWindow,
    /// Toggle the zoom-out overview: every window as a tile in a grid; pick
    /// one to switch to.
    Overview,
    /// Enter copy-mode on the active pane (prefix + `[`).
    CopyMode,
    /// Grow/shrink the active pane toward a direction (prefix + Shift-H/J/K/L).
    ResizePane(FocusDir),
    /// Reveal the Observatory's file manager, or hide it when already active.
    FileSidebarToggle,
    /// Toggle the Project sidebar on the left.
    SidebarToggle,
    /// Toggle the right-hand Observatory without changing its selected view.
    Observatory,
    /// Move the active Tab one place within its Project, wrapping at the edge.
    MoveTab(TabMoveDirection),
    /// Swap focus with the previously focused Pane in the active Tab.
    LastPane,
    /// Open the workspace-level day timeline (docs/27).
    Today,
    /// Change the active Tab arrangement while retaining its manual splits.
    PaneLayout(uniterm_core::layout::PaneLayout),

    /// Create a child Tab under the current Tab.
    NewStackTab,
    /// Promote the current child Tab to a top-level Tab.
    UnstackTab,
    /// Set and remember the Files ordering without rereading directories.
    FileSort(FileSort),
    /// Open Workspace Overwatch controls.
    Overwatch,

    /// Open client-local saved SSH Servers.
    Servers,
    /// Return from a remote machine to the original local Workspace.
    LocalMachine,
    /// Open the Workspace fuzzy switcher.
    Switcher,
    /// Open the opt-in native orchestration graph.
    RunGraph,
}

/// A bounded read-only landing preview may bypass the ordered journal writer.
/// The full query still follows every preceding append through the normal seam.
#[derive(Clone, Debug)]
pub struct TimelinePreviewRequest {
    pub name: String,
    pub through: u64,
    pub generation: u64,
}

/// Query generations keep slow history reads from replacing a newer selected day.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum TimelineRequester {
    View { generation: u64 },
    Control { connection: u64, id: u64 },
}

/// Split orientation on the wire (maps to `uniterm_core::SplitDir`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SplitAxis {
    /// Side by side.
    LeftRight,
    /// Stacked.
    TopBottom,
}

/// One bounded step in the active Project's Tab ordering.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum TabMoveDirection {
    Previous,
    Next,
}

/// Focus direction on the wire (maps to `uniterm_core::Direction`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FocusDir {
    Left,
    Right,
    Up,
    Down,
}

/// One bounded step in the Workspace Project ordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProjectMoveDirection {
    Up,
    Down,
    /// Move to the beginning without changing the other Projects' order.
    Top,
    /// Move to the end without changing the other Projects' order.
    Bottom,
}

/// The Tab a move would act on, identified by a Pane that lives in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabMoveSource {
    pub pane: PaneId,
    /// The Project that owned the Tab when the offer was made.
    pub project: ProjectId,
    /// Its Tab label as the strip shows it, for the picker title.
    pub label: String,
    /// Child Tabs that move with it.
    pub children: u32,
}

/// One Project of the same Workspace that can receive a moved Tab.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabMoveDestination {
    pub project: ProjectId,
    pub name: String,
    pub root: String,
}
