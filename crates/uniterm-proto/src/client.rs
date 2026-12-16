//! Requests and input from the attach client.

use crate::{
    ArtifactClaim, CombinedProjectsView, Command, ImportedWorkspace, InboxReadCursor, LaunchTarget,
    MouseKind, OrchestrationKind, PaneId, ProjectId, ProjectMoveDirection, RoleProviderSelection,
    RunForkRequest, RunId, SettingsPatch, StopScope, SubmissionStatus, TabMoveDirection,
    TaskLaunchOptions, TaskQuery, WaitingAction, WorkspaceImportMode, WorktreeOperation,
};
use serde::{Deserialize, Serialize};
use uniterm_core::AgentStatus;

/// Input and lifecycle a client sends to the server.
///
/// Variants are append-only because bincode encodes their ordinal on the wire.
/// Inserting or reordering one disconnects clients attached to an older server.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ClientMessage {
    Attach {
        term: String,
        cols: u16,
        rows: u16,
    },
    Input(Vec<u8>),
    Resize {
        cols: u16,
        rows: u16,
    },
    Detach,
    /// A built-in multiplexer command from a prefix keybinding.
    Command(Command),
    /// Request session info (window/pane counts) without attaching; used by
    /// `uniterm ls`. The server replies with [`crate::ServerMessage::Info`].
    ListInfo,
    /// Ask the server to stop (kill its panes and exit); used by `uniterm kill`.
    KillServer,
    /// Ask the server to send a full frame (redraw). The client uses this to
    /// restore pane content after a client-side overlay closes.
    Refresh,
    /// The attach terminal regained focus or resumed after suspension. Render
    /// caches may no longer describe the physical display, so the server
    /// sends this client a complete authoritative frame.
    FocusGained,
    /// Launch a new task from the New Task overlay. Workflow and relay forms
    /// enter the native guarded orchestration path; a plain task creates one
    /// Pane with provider-owned interactive launch arguments.
    NewTask {
        prompt: String,
        relay: bool,
        /// The agent to run (`@agent` in the input); `None` = first installed.
        agent: Option<String>,
        /// Explicit `@role=provider` choices. Unspecified roles use `agent`,
        /// then the first installed provider.
        role_providers: Vec<RoleProviderSelection>,
        /// Launch this workflow template (role panes + the engine) instead of
        /// a single task pane.
        workflow: Option<String>,
        /// Exact Project name or canonical root. `None` selects the active
        /// Project in this Workspace.
        project: Option<String>,
        options: TaskLaunchOptions,
    },
    /// The completion contract (docs/07): an agent inside a role pane ran
    /// `uniterm workflow submit <token> ...`; the CLI delivers it here over
    /// the socket named in `$UNITERM_SOCKET`. The engine ignores forged or
    /// stale tokens.
    WorkflowSubmit {
        token: u64,
        failed: bool,
        /// `approved` / `fix` / `replan` (verifier only).
        verdict: Option<String>,
        /// One-line findings, echoed to the role that receives the loopback.
        summary: String,
    },
    /// Request the Observatory fleet snapshot; the server replies with
    /// [`crate::ServerMessage::Fleet`].
    Observatory,
    /// Request the task list; the server replies with [`crate::ServerMessage::Tasks`].
    Tasks,
    /// Request the Manage Agents snapshot (registry + install/connector/running
    /// state); the server replies with [`crate::ServerMessage::Agents`].
    Agents,
    /// Install or remove the provider's notify-hook connector (whichever its
    /// current state implies), then reply with a fresh [`crate::ServerMessage::Agents`].
    ConnectorToggle {
        agent: String,
    },
    /// Start an agent from the Manage Agents modal.
    AgentLaunch {
        agent: String,
        target: LaunchTarget,
    },
    /// Focus the exact agent pane selected in the Observatory.
    AgentFocus {
        pane: PaneId,
    },
    /// Stop one selected agent pane from the Observatory.
    AgentStop {
        pane: PaneId,
    },
    /// Stop every running agent within `scope` by closing its pane, then
    /// reply with a fresh [`crate::ServerMessage::Agents`]. The scope is explicit on
    /// the wire (invariant 9: a bulk action must never reach into unrelated
    /// work, and narrowing it later must not be a protocol migration).
    AgentsStopAll {
        scope: StopScope,
        /// The human confirmed the bulk stop in the client. The server
        /// records the decision before closing any Pane and refuses an
        /// unconfirmed request.
        confirmed: bool,
    },
    /// Request autocomplete data for the New Task input; the server replies
    /// with [`crate::ServerMessage::Suggestions`] (actual Workspace Project names).
    Suggest,
    /// Task-manager actions; each is applied, logged, and answered with a
    /// fresh [`crate::ServerMessage::Tasks`] so the open modal refreshes.
    TaskSetStatus {
        id: u64,
        status: uniterm_core::TaskStatus,
    },
    TaskRetitle {
        id: u64,
        title: String,
    },
    TaskDelete {
        id: u64,
    },
    /// Create a task without launching a pane (New Task overlay `/save <title>`).
    SaveTask {
        title: String,
    },
    /// Rename the active window (shown in the status line, persisted). An
    /// empty name clears back to the bare number. Not a [`Command`] because
    /// commands stay `Copy`.
    RenameWindow {
        name: String,
    },
    /// Rename the session: the socket, snapshot, and event log follow the new
    /// name. Ignored if empty/unchanged or the name is already taken.
    RenameSession {
        name: String,
    },
    /// Request the durable Workspace > Project > Tab > Pane projection.
    WorkspaceState,
    /// Add a project to this Workspace and open its first Tab at `root`.
    ProjectCreate {
        name: String,
        root: String,
    },
    /// Rename a project without changing its stable scope id.
    ProjectRename {
        project: ProjectId,
        name: String,
    },
    /// Move a Project one place in the durable Workspace ordering.
    ProjectMove {
        project: ProjectId,
        direction: ProjectMoveDirection,
    },
    /// Switch to the project's last active Tab.
    ProjectSwitch {
        project: ProjectId,
    },
    /// Remove a project and close every Pane it owns. `confirmed` carries the
    /// human's explicit confirmation from the client; the server records the
    /// guardrail decision before the first Pane closes and refuses an
    /// unconfirmed request.
    ProjectRemove {
        project: ProjectId,
        confirmed: bool,
    },
    /// Install or merge a validated Desktop hierarchy. The migration CLI
    /// canonicalizes paths and resolves Workspace conflicts before this
    /// message reaches the server; the server remains authoritative for
    /// creating Projects, Tabs, and fresh shell Panes.
    WorkspaceImport {
        workspace: ImportedWorkspace,
        mode: WorkspaceImportMode,
    },
    /// Open/refresh the Settings surface from server-authoritative values.
    Settings,
    /// Apply a schema-backed partial update, then persist it atomically.
    SettingsApply(SettingsPatch),
    /// Explain the evidence and authority behind one pane's detected agent.
    AgentExplain {
        pane: Option<PaneId>,
    },
    /// Publish a metadata row for one Pane. Empty values remove the key. A TTL
    /// arms one event-driven expiry deadline rather than a periodic sweep.
    PaneMetadata {
        pane: PaneId,
        key: String,
        value: String,
        ttl_seconds: Option<u64>,
    },
    /// Publish durable Project metadata such as branch or environment.
    ProjectMetadata {
        project: ProjectId,
        key: String,
        value: String,
    },
    /// The client started (or stopped) compositing an overlay over the frame.
    /// While one is up, the client's terminal state no longer matches the
    /// server's per-client render caches (cursor/SGR), so incremental damage
    /// must re-emit absolute positions and styles every batch.
    OverlayVisible {
        on: bool,
    },
    /// A mouse event at 1-based cell `(x, y)`. The server resolves it: over a
    /// pane it focuses the pane; over a status-line window number it selects
    /// that window.
    Mouse {
        x: u16,
        y: u16,
        kind: MouseKind,
    },
    /// Request the live Workspace > Project > Tab > Pane projection.
    PaneList,
    /// Focus one stable Pane id anywhere in this Workspace.
    PaneFocus {
        pane: PaneId,
    },
    /// Focus one 1-based Tab and optional 1-based Pane ordinal within a
    /// Project. A missing Pane keeps that Tab's remembered active Pane.
    HierarchyFocus {
        project: ProjectId,
        tab: u32,
        pane: Option<u32>,
    },
    /// Move the active Tab one place within its Project, wrapping at either end.
    TabMove {
        direction: TabMoveDirection,
    },
    /// Read a bounded plain-text projection owned by the server grid.
    PaneRead {
        pane: PaneId,
        lines: u32,
    },
    /// Send exact bytes to one stable Pane without changing visual focus.
    PaneSend {
        pane: PaneId,
        bytes: Vec<u8>,
    },
    /// Wait until bounded recent output contains a literal string. The server
    /// evaluates this only on PTY output and the armed deadline.
    PaneWaitOutput {
        pane: PaneId,
        needle: String,
        timeout_ms: u64,
    },
    /// Wait for one smoothed agent status. This follows reconciled status
    /// transitions rather than polling the pane or process table.
    AgentWait {
        pane: PaneId,
        status: AgentStatus,
        timeout_ms: u64,
    },
    /// Workspace-scoped permission automation; an explicit on/off request applies immediately.
    AutoApprove {
        enabled: Option<bool>,
        /// Retained for wire compatibility; the mode toggle needs no confirmation.
        #[serde(default)]
        confirmed: bool,
    },
    /// Request active human-attention items for this Workspace.
    WaitingList,
    /// Apply one semantic action to a waiting item.
    WaitingAct {
        id: u64,
        action: WaitingAction,
        /// Required only for [`WaitingAction::Answer`].
        text: String,
    },
    /// Arm delegated answering for one agent Pane. Running the CLI verb is
    /// the human's explicit consent, so no confirmation flag is carried.
    DelegationArm {
        pane: PaneId,
    },
    /// Stop delegated answering for one Pane.
    DelegationDisarm {
        pane: PaneId,
    },
    /// Inspect armed delegations, optionally scoped to one Pane.
    DelegationStatus {
        pane: Option<PaneId>,
    },
    /// Dry-run the delegation verdict for one Pane's active waiting item.
    DelegationExplain {
        pane: PaneId,
    },
    /// Version 3 orchestration completion contract shared by workflows and relays.
    OrchestrationSubmit {
        kind: OrchestrationKind,
        token: u64,
        status: SubmissionStatus,
        verdict: Option<String>,
        summary: String,
        artifacts: Vec<ArtifactClaim>,
    },
    /// Attach this binary connection directly to one Pane without rendering
    /// Workspace chrome or changing Workspace focus.
    PaneAttach {
        pane: PaneId,
        role: PaneAttachRole,
    },
    /// Request the active human-to-agent direction queue.
    InstructionList,
    /// Queue direction for the currently active invocation in one Pane.
    InstructionAdd {
        pane: PaneId,
        author: uniterm_core::InstructionAuthor,
        text: String,
    },
    /// Replace queued direction with a fresh durable identity.
    InstructionReplace {
        id: u64,
        author: uniterm_core::InstructionAuthor,
        text: String,
    },
    /// Cancel queued direction without writing to its Pane.
    InstructionCancel {
        id: u64,
    },
    /// Explicitly bypass the cooperative-ready gate for one instruction.
    InstructionSendNow {
        id: u64,
    },
    /// Run one server-owned worktree lifecycle operation.
    Worktree {
        operation: WorktreeOperation,
    },
    /// Inspect native run relationships without opening the Observatory.
    RunList {
        project: Option<ProjectId>,
        active_only: bool,
    },
    /// Inspect typed artifact ownership without attaching a TTY.
    ArtifactList {
        project: Option<ProjectId>,
        run: Option<RunId>,
        include_superseded: bool,
    },
    /// Create a worktree-backed child of one active workflow or relay.
    RunFork {
        fork: RunForkRequest,
    },
    /// Request the host-owned Workspace catalog. Disk and sibling-socket
    /// probes run on the agent runtime, never on the mio core loop.
    WorkspaceList,
    /// Refresh the executable search path from a remote bridge before its
    /// Attach frame. This is process-local machine state, not durable
    /// Workspace state, and lets a live server recover from SSH's restricted
    /// non-interactive environment without a restart.
    RemoteEnvironment {
        search_path: Vec<String>,
    },
    /// Install supported connectors for installed CLIs, preserving existing hooks.
    ConnectorsInstallAll,

    /// Read user and OS instruction files for Agents config.
    AgentConfigFiles,
    /// Create if absent and edit a listed global configuration file.
    AgentConfigEdit {
        path: String,
    },
    /// Stop task projection updates when its view closes.
    TasksClose,
    /// Open the composer with a saved task or execution attempt.
    TaskCompose {
        id: u64,
    },
    /// Update the durable description without changing launch ownership.
    TaskNotes {
        id: u64,
        notes: String,
    },
    /// Change the subscribed page or server-side filters.
    TaskPage {
        query: TaskQuery,
    },
    /// Continue the selected-task transfer. Offset zero starts a fresh snapshot.
    TaskDetail {
        id: u64,
        offset: usize,
    },
    /// Change the root for future launches without changing running Panes.
    ProjectDirectory {
        project: ProjectId,
        root: String,
    },
    /// Apply a supervisor operation through the same control path.
    Overwatch {
        operation: uniterm_core::overwatch::Operation,
    },
    /// Subscribe only while the dedicated switcher is visible.
    SwitcherSubscribe {
        on: bool,
    },
    /// Stop attachment-local attention effects when its terminal loses focus.
    FocusLost,
    /// Explicitly transfer this Workspace to the verified installed release.
    UpgradeServer {
        release: String,
    },
    /// Resolve Project channels on the attached Workspace host.
    InboxProjects {
        request: u64,
    },
    /// Read the next page in creation order.
    InboxRead {
        request: u64,
        project: ProjectId,
        cursor: Option<InboxReadCursor>,
    },
    /// Set or clear this attachment's opt-in combined local/remote Projects rail.
    /// Sent only after the server advertises support in [`crate::SettingsSnapshot`].
    CombinedProjects(Option<CombinedProjectsView>),
    /// Ask which Tab "Move to..." would move and which Projects can receive it.
    /// `clicked` is set by a Tab context menu: the server then answers only
    /// for the Tab this attachment right-clicked to open it, and refuses if
    /// that Tab closed or changed. Otherwise it answers for the active Tab.
    /// `request` is echoed so a reply that arrives after its picker was
    /// dismissed or replaced can be told apart and dropped.
    TabMoveTargets {
        clicked: bool,
        request: u64,
    },
    /// Move the Tab that holds `pane`, with its child Tabs, to another Project
    /// of this Workspace. The Pane is the identity the server offered in
    /// [`crate::ServerMessage::TabMoveTargets`], so a Tab that closed or changed
    /// Project under an open picker is refused instead of replaced.
    TabMoveToProject {
        pane: PaneId,
        from: ProjectId,
        project: ProjectId,
    },
    /// Create a fresh checkout on this host and register it as a Project.
    ProjectClone {
        name: String,
        root: String,
        url: String,
    },
    /// Edit the Tab pinned by this attachment's context menu. An empty name
    /// restores automatic naming. Only send this for a target from [`crate::ServerMessage::OpenMenu`].
    RenameClickedTab {
        pane: PaneId,
        name: String,
    },
}

/// Input authority requested by a direct Pane attachment.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum PaneAttachRole {
    /// Receives snapshots and damage but can never write to the PTY.
    Observer,
    /// Receives input authority only when no controller already owns the Pane.
    Controller,
    /// Revokes the current controller and takes input authority explicitly.
    Takeover,
}

impl PaneAttachRole {
    /// Whether this role is allowed to route input to the Pane.
    pub fn can_control(self) -> bool {
        matches!(self, Self::Controller | Self::Takeover)
    }
}
