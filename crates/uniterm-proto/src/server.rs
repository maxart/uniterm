//! Replies and updates from the server to an attached client.

use crate::{
    AgentConfigFile, AgentDetectionInfo, AgentInfo, ArtifactEntry, ChimeKind, ChromeAction,
    ChromeMenu, CombinedProjectSource, DelegationEntry, DevServerEntry, FleetEntry, InboxDelta,
    InboxPageStatus, InboxPost, InstructionEntry, PaneAttachRole, PaneId, PaneInfo, ProjectId,
    ProjectInfo, RunEntry, RunForkResult, ServerActivation, SettingsSnapshot, SwitcherEntry,
    TabMoveDestination, TabMoveSource, TaskDetailChunk, TaskEntry, TaskProviderOptions, TaskQuery,
    WaitingEntry, WorkspaceInfo, WorktreeResult,
};
use serde::{Deserialize, Serialize};
use uniterm_core::AgentStatus;

/// What the server sends a client. Carries the minimal damage-diff render ops
/// produced by the renderer (pre-encoded escape sequences).
///
/// Variants are append-only because bincode encodes their ordinal on the wire.
/// Inserting or reordering one makes older peers decode a different message.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ServerMessage {
    /// Pre-encoded terminal escape sequences (changed cells + cursor position).
    RenderOps(Vec<u8>),
    /// The session was renamed: attached clients update the socket path they
    /// believe they are on (switcher "current" detection, rename prefill).
    SessionRenamed {
        name: String,
    },
    /// Autocomplete data for the New Task input (reply to
    /// [`crate::ClientMessage::Suggest`]): actual Projects in this
    /// Workspace, and the agents installed on this machine.
    Suggestions {
        projects: Vec<String>,
        agents: Vec<String>,
        launch: Vec<TaskProviderOptions>,
        active_project: String,
        project_roots: Vec<(String, String)>,
    },
    Bell,
    /// The server acknowledges a detach; the client should exit cleanly.
    Detached,
    /// The pane's process exited; the client should exit.
    Exited,
    /// Reply to [`crate::ClientMessage::ListInfo`]: the session's window and pane counts.
    Info {
        windows: u32,
        panes: u32,
    },
    /// Reply to [`crate::ClientMessage::Observatory`]: the fleet of agent panes, already
    /// sorted with the ones needing a human first.
    Fleet {
        entries: Vec<FleetEntry>,
    },
    /// Live local web servers for the current Workspace's Observatory.
    DevServers {
        entries: Vec<DevServerEntry>,
    },
    /// Ask this local attach client to open a user-clicked HTTP(S) link.
    OpenUrl {
        url: String,
    },
    /// Reply to [`crate::ClientMessage::Tasks`]: the session's tasks, ordered
    /// active-first.
    Tasks {
        items: Vec<TaskEntry>,
        total: usize,
        query: TaskQuery,
        revision: u64,
    },
    /// Reply to [`crate::ClientMessage::Agents`]: every registry provider with its
    /// install, connector, and running state (the Manage Agents snapshot).
    Agents {
        auto_approve: bool,
        auto_update_connectors: bool,
        auto_install_connectors: bool,
        items: Vec<AgentInfo>,
        error: Option<String>,
    },
    /// The durable hierarchy for the current Workspace.
    Workspace {
        name: String,
        active_project: ProjectId,
        projects: Vec<ProjectInfo>,
    },
    /// Result of one explicit Desktop hierarchy import.
    WorkspaceImported {
        projects_added: u32,
        tabs_added: u32,
        projects_merged: u32,
        error: Option<String>,
    },
    Settings {
        /// Boxed: the snapshot is by far the largest payload and would
        /// otherwise size every `ServerMessage` on the render path.
        settings: Box<SettingsSnapshot>,
        saved: bool,
        error: Option<String>,
    },
    AgentExplanation {
        entries: Vec<AgentDetectionInfo>,
    },
    /// Ask the attach client to composite one existing dropdown at an exact
    /// server-owned chrome anchor. The server resolves the click target so
    /// menu hit testing cannot drift from the rendered Tab or sidebar.
    OpenMenu {
        menu: ChromeMenu,
        /// 1-based anchor cell, matching terminal mouse coordinates.
        x: u16,
        /// 1-based anchor cell, matching terminal mouse coordinates.
        y: u16,
        /// Minimum dropdown width, normally the owning sidebar or Tab width.
        width: u16,
        /// Open above the anchor (Agents footer/bottom status) instead of below.
        open_up: bool,
        /// Clicked Tab and its explicit name (empty for automatic naming).
        /// Older readers skip this optional suffix and older hosts omit it.
        #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
        tab: Option<(PaneId, String)>,
    },
    /// Ask the attach client to open the surface selected by an always-visible
    /// chrome button, without displaying an intermediate dropdown.
    OpenChromeAction {
        action: ChromeAction,
    },
    /// Reply to [`crate::ClientMessage::PaneList`] with live Pane locations.
    Panes {
        workspace: String,
        panes: Vec<PaneInfo>,
    },
    /// Reply to [`crate::ClientMessage::PaneFocus`] so automation can detect stale ids.
    PaneFocused {
        pane: PaneId,
        found: bool,
    },
    /// Reply to [`crate::ClientMessage::HierarchyFocus`] with the stable Pane that
    /// ultimately received focus, or `None` when any location was stale.
    HierarchyFocused {
        project: ProjectId,
        tab: u32,
        pane: Option<u32>,
        focused: Option<PaneId>,
    },
    /// Confirmation for a semantic Tab reorder request.
    TabMoved {
        moved: bool,
    },
    /// Set the outer terminal's title from server-owned session state.
    WindowTitle {
        title: String,
    },
    /// Bounded server-grid output for automation and diagnostics.
    PaneOutput {
        pane: PaneId,
        found: bool,
        text: String,
        truncated: bool,
    },
    /// Acknowledgement for exact Pane input.
    PaneSent {
        pane: PaneId,
        found: bool,
        /// False when the pane exists but the bytes were dropped because its
        /// pending-input queue is full. Automation must not treat `found` as
        /// delivery: a silently dropped keystroke breaks any script built on
        /// send-then-wait.
        accepted: bool,
    },
    /// Completion of an event-driven output wait.
    PaneOutputWaited {
        pane: PaneId,
        found: bool,
        matched: bool,
        timed_out: bool,
        text: String,
        truncated: bool,
    },
    /// Completion of an event-driven agent-status wait.
    AgentWaited {
        pane: PaneId,
        found: bool,
        matched: bool,
        timed_out: bool,
        status: Option<AgentStatus>,
    },
    /// Authoritative result of an agent launch request. `None` means the
    /// provider was unavailable or the PTY spawn failed.
    AgentLaunchResult {
        agent: String,
        pane: Option<PaneId>,
    },
    /// Authoritative current approval mode for this Workspace.
    AutoApproval {
        enabled: bool,
        error: Option<String>,
    },
    /// Active human-attention items, ordered by durable id.
    Waiting {
        items: Vec<WaitingEntry>,
    },
    /// Result of one waiting action followed by the fresh active projection.
    WaitingActed {
        id: u64,
        found: bool,
        accepted: bool,
        items: Vec<WaitingEntry>,
    },
    /// Armed delegations and their hourly budget consumption. `error`
    /// carries why an arm request failed (no bound agent, unverified
    /// provider); it is never set for status and disarm replies.
    Delegation {
        entries: Vec<DelegationEntry>,
        #[serde(default)]
        error: Option<String>,
    },
    /// The verdict the delegate would reach for a Pane's active waiting item
    /// right now; nothing is answered.
    DelegationExplained {
        pane: PaneId,
        found: bool,
        verdict: uniterm_core::DelegateVerdict,
    },
    /// A direct Pane stream was established. Geometry remains server-owned;
    /// client resize messages request only a fresh projection.
    PaneAttached {
        pane: PaneId,
        role: PaneAttachRole,
        cols: u16,
        rows: u16,
    },
    /// A direct Pane stream could not be established.
    PaneAttachRejected {
        pane: PaneId,
        reason: String,
    },
    /// A takeover removed this connection's input authority. The stream
    /// remains attached as an observer.
    PaneAttachRevoked {
        pane: PaneId,
        reason: String,
    },
    /// Active human-to-agent instructions, ordered by durable creation.
    Instructions {
        items: Vec<InstructionEntry>,
    },
    /// Result of one semantic instruction mutation and the fresh projection.
    InstructionChanged {
        id: u64,
        found: bool,
        accepted: bool,
        items: Vec<InstructionEntry>,
    },
    /// Git-authoritative result of one worktree lifecycle operation.
    Worktrees(WorktreeResult),
    /// Workspace-scoped native run graph projection.
    Runs {
        /// Workspace that owns this graph projection.
        workspace: String,
        /// Retained runs after the requested filters are applied.
        runs: Vec<RunEntry>,
    },
    /// Workspace-scoped typed artifact ledger projection.
    Artifacts {
        workspace: String,
        artifacts: Vec<ArtifactEntry>,
    },
    /// Result of one worktree-backed child Run launch.
    RunForked(RunForkResult),
    /// The active Pane contains another Uniterm attach client. While enabled,
    /// one prefix targets the nested client and a doubled prefix reaches this
    /// outer client, so SSH-nested sessions retain their native shortcuts.
    NestedInput {
        enabled: bool,
    },
    /// Host-owned Workspaces available to a local or SSH attach client.
    Workspaces {
        current: String,
        entries: Vec<WorkspaceInfo>,
    },
    /// Authoritative outcome of one Project creation request. The following
    /// [`ServerMessage::Workspace`] remains the hierarchy projection.
    ProjectCreated {
        error: Option<String>,
    },
    /// An agent notification the client should make audible. The Workspace
    /// decides the sound; the client plays it where the human is, so a remote
    /// Workspace chimes locally. `pane_active` lets the client stay quiet for
    /// a completion in the Pane the human is already looking at.
    Chime {
        kind: ChimeKind,
        sound: uniterm_core::NotificationSound,
        file: String,
        pane_active: bool,
    },
    /// On-demand global configuration previews and errors.
    AgentConfigFiles {
        items: Vec<AgentConfigFile>,
    },
    /// Close the settings modal only after successful editor preparation.
    AgentConfigOpened {
        error: Option<String>,
    },
    /// Launch acknowledgment keeps rejected drafts editable.
    TaskStarted {
        error: Option<String>,
    },
    /// Composer seed resolved within this Workspace.
    TaskDraft {
        task: Box<TaskEntry>,
    },
    /// Exact selected-task data, fetched on demand in bounded chunks.
    TaskDetail {
        chunk: TaskDetailChunk,
    },
    /// A missing Task or invalid transfer must release pending UI state.
    TaskDetailError {
        id: u64,
        error: String,
    },
    /// Authoritative directory-change outcome, followed by Workspace state.
    ProjectDirectoryChanged {
        project: ProjectId,
        error: Option<String>,
    },
    /// Open or refresh native Workspace supervisor controls.
    Overwatch {
        state: uniterm_core::overwatch::State,
        providers: Vec<String>,
        open: bool,
    },

    /// Client-local machine navigation, independent of remote Workspace IDs.
    MachineNavigation {
        local: bool,
    },
    /// Bounded switcher projection. Updates never reopen a dismissed surface.
    Switcher {
        open: bool,
        enabled: bool,
        entries: Vec<SwitcherEntry>,
    },
    /// Friendly native model and effort choices for the requesting picker.
    OverwatchModels {
        request: u64,
        catalog: uniterm_core::agent_models::ModelCatalog,
    },
    /// Event-driven host palette change, including for remote client overlays.
    ThemeChanged {
        theme: uniterm_core::Theme,
    },
    /// Acknowledged by the replacement after commit or by the serving source on refusal.
    ServerUpgradeResult(ServerActivation),
    /// Available messageboards in sidebar order.
    InboxProjects {
        request: u64,
        active: ProjectId,
        projects: Vec<(ProjectId, String)>,
    },
    /// A page from the selected board.
    InboxPage {
        request: u64,
        project: ProjectId,
        posts: Vec<InboxPost>,
        status: InboxPageStatus,
        notice: Option<String>,
    },
    /// Retire this Project id from an open reader, including all loaded and pending pages.
    InboxProjectRemoved {
        project: ProjectId,
    },
    /// The requested rename failed during namespace or durable publication.
    WorkspaceRenameFailed {
        error: String,
    },
    /// Extended Inbox pages are sent only when the request opted into live row updates.
    InboxThreadPage {
        request: u64,
        project: ProjectId,
        posts: Vec<InboxPost>,
        parents: Vec<(u64, u64)>,
        status: InboxPageStatus,
        notice: Option<String>,
    },
    /// Upserts and removals after the attachment's last completed Project snapshot.
    InboxDelta {
        request: u64,
        project: ProjectId,
        delta: InboxDelta,
        notice: Option<String>,
    },
    /// Client clicked an external host's Project in its combined Projects rail.
    CombinedProjectSelect {
        source: CombinedProjectSource,
        project: ProjectId,
    },
    /// The exact Tab a "Move to..." would move and its possible destinations.
    /// `error` explains an empty offer, such as a Workspace with one Project.
    TabMoveTargets {
        request: u64,
        source: Option<TabMoveSource>,
        projects: Vec<TabMoveDestination>,
        error: Option<String>,
    },
    /// Outcome of [`crate::ClientMessage::TabMoveToProject`]. Nothing changed on error.
    TabMovedToProject {
        error: Option<String>,
    },
    /// Outcome for the initiating clone dialog, even if it was hidden.
    ProjectCloned {
        error: Option<String>,
    },

    /// Decoded from the optional footer-click extension of MachineNavigation.
    MachineRail(MachineRail),
}

/// The host supplies exact zero-based rail geometry and the selected native
/// tab strip. Saved profiles and all connection decisions stay on the client.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MachineRail {
    /// Reject a stale click after the terminal dimensions change.
    pub size: (u16, u16),
    /// Left rail interior above the selector, excluding the divider.
    pub body: uniterm_core::Rect,
    /// Complete, visible two-row card slots in the rail.
    pub cards: Vec<uniterm_core::Rect>,
    /// Hit area of Local on the shared selector row.
    pub local: uniterm_core::Rect,
    /// Same native render ops as a Workspace frame with Servers selected.
    pub selector: Vec<u8>,
    /// Add, Manage and (when space permits) Connect in paint order.
    pub buttons: Vec<uniterm_core::Rect>,
    /// The client alone knows whether Connect should be enabled.
    pub enable_connect: Vec<u8>,
}
