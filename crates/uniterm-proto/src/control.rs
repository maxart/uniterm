//! Versioned JSON control requests, results and subscription events.

use crate::{
    overwatch, ArtifactClaim, ArtifactEntry, DelegationEntry, FileSort, FleetEntry, InboxIdentity,
    InstructionEntry, LaunchTarget, OrchestrationKind, OrchestrationLaunch, PaneId, PaneInfo,
    ProjectId, ProjectInfo, ProjectMoveDirection, RunEntry, RunForkRequest, RunForkResult, RunId,
    SplitAxis, StopScope, SubmissionStatus, TabMoveDirection, TaskDetailChunk, TaskEntry,
    TaskLaunchRequest, TaskQuery, WaitingAction, WaitingEntry, WorkspaceBuild, WorktreeResult,
};
use serde::{Deserialize, Serialize};

/// Version of the neutral local control API.
pub const CONTROL_API_VERSION: u32 = 1;
/// Maximum encoded request or response line retained by the control transport.
pub const CONTROL_MAX_FRAME_BYTES: u32 = 1024 * 1024;
/// No fixed connection count limit; admission depends on OS resources.
/// The existing numeric capability field remains compatible with v1 clients.
pub const CONTROL_MAX_CONNECTIONS: u32 = u32::MAX;
/// Maximum pending response and event frames retained for one connection.
pub const CONTROL_MAX_QUEUED_FRAMES: u32 = 64;
/// Maximum parsed requests waiting for the agent-runtime dispatcher.
pub const CONTROL_MAX_QUEUED_REQUESTS: u32 = 64;

/// One NDJSON request. Every operation names its Workspace explicitly so a
/// connection can never inherit an unrelated agentic scope.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ControlRequest {
    pub version: u32,
    pub id: u64,
    pub workspace: String,
    #[serde(flatten)]
    pub command: ControlCommand,
}

/// Stable first-slice command vocabulary for local automation.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum ControlCommand {
    /// Inspect this engine and optionally prepare descriptor capacity for recovery.
    Doctor {
        repair: bool,
    },
    /// Close a confirmed recovery target only if a Workspace Pane will remain.
    /// A distinct method prevents older decoders from ignoring the precondition.
    DoctorClose {
        pane: PaneId,
        #[serde(default)]
        confirmed: bool,
    },
    /// Preview or confirm removal of Projects without observed activity today.
    OverwatchPrune {
        expected_sequence: Option<u64>,
        expected_date: Option<String>,
        #[serde(default)]
        projects: Vec<ProjectId>,
        #[serde(default)]
        confirmed: bool,
    },
    /// Complete metadata-only current Workspace inventory for the supervisor.
    OverwatchContext,
    /// Continue a bounded inventory at one unchanged Workspace event cursor.
    OverwatchContextPage {
        offset: usize,
        limit: u16,
        expected_sequence: Option<u64>,
    },
    /// Open client-owned saved SSH Servers; records remain local to each client machine.
    ServersOpen,
    /// Open the Workspace navigation surface in attached clients.
    Switcher,
    /// Workspace supervisor lifecycle, shared with the native controls.
    Overwatch {
        operation: uniterm_core::overwatch::Operation,
    },
    /// Project-scoped collaboration. Identity is revalidated for every request.
    Inbox {
        project: Option<ProjectId>,
        identity: Option<InboxIdentity>,
        epoch: Option<u64>,
        operation: uniterm_core::inbox::Operation,
    },
    /// The administrator's SSH bridge attests a linked agent for a single Project.
    InboxPeer {
        project: ProjectId,
        author: uniterm_core::inbox::Author,
        proof: String,
        epoch: Option<u64>,
        operation: uniterm_core::inbox::Operation,
    },
    /// Group the Tab containing `pane` under another Tab, or detach it.
    TabStack {
        pane: PaneId,
        parent: Option<PaneId>,
    },
    /// Set the arrangement of the Tab containing this stable Pane.
    PaneLayout {
        pane: PaneId,
        mode: uniterm_core::layout::PaneLayout,
    },
    /// Move a Pane within its Project, preserving its process. No Tab means a new Tab.
    PaneMove {
        pane: PaneId,
        project: ProjectId,
        tab: Option<u32>,
    },
    /// Read a bounded page of local-day evidence without exposing raw prompts.
    TimelineQuery {
        date: String,
        #[serde(default)]
        filter: String,
        #[serde(default)]
        before: Option<u64>,
    },
    /// Save a deliberate breadcrumb in the owning Workspace event stream.
    TimelineNote {
        project: ProjectId,
        #[serde(default)]
        pane: Option<PaneId>,
        text: String,
    },
    /// Start a provider in a new Tab with an explicit Workspace capability scope.
    TimelineManager {
        agent: String,
        project: ProjectId,
        manage: bool,
        #[serde(default)]
        background: bool,
    },
    /// Explicit semantic prompt retention requires protected storage.
    TimelinePrompt {
        pane: PaneId,
        text: String,
    },
    /// Explicitly resume a recorded provider session into a new Tab.
    TimelineResume {
        sequence: u64,
    },
    /// Reveal Today without changing the remembered Project or Pane.
    TimelineOpen,
    /// Open the opt-in native orchestration graph.
    RunGraphOpen,
    /// A historical jump must still identify the same live invocation.
    TimelineFocus {
        pane: PaneId,
        invocation: u64,
    },
    Capabilities,
    WorkspaceSnapshot,
    PaneList,
    PaneRead {
        pane: PaneId,
        lines: u32,
    },
    /// Send human-writable UTF-8 terminal input. JSON escapes cover control
    /// bytes such as newline and escape without exposing integer arrays.
    PaneSend {
        pane: PaneId,
        text: String,
    },
    /// Paste literal text using the target terminal's negotiated paste mode.
    /// Submit presses Enter (CR) outside the paste; an empty text submits an
    /// already typed prompt without inserting another character.
    PanePaste {
        pane: PaneId,
        text: String,
        #[serde(default)]
        submit: bool,
    },
    Subscribe {
        after_sequence: u64,
    },
    InstructionList,
    InstructionAdd {
        pane: PaneId,
        text: String,
    },
    InstructionReplace {
        id: u64,
        text: String,
    },
    InstructionCancel {
        id: u64,
    },
    InstructionSendNow {
        id: u64,
    },
    WorktreeList,
    WorktreeAdd {
        name: String,
        repository: String,
        path: String,
        base: Option<String>,
    },
    WorktreeOpen {
        project: ProjectId,
    },
    WorktreeRemove {
        project: ProjectId,
        force: bool,
    },
    WorktreeCleanup {
        project: ProjectId,
    },
    /// Inspect the durable native run graph in this Workspace.
    RunList {
        project: Option<ProjectId>,
        active_only: bool,
    },
    /// Inspect the durable typed artifact ledger in this Workspace.
    ArtifactList {
        project: Option<ProjectId>,
        run: Option<RunId>,
        #[serde(default)]
        include_superseded: bool,
    },
    /// Launch a native workflow or relay through the same semantic server path
    /// as the interactive New Task surface.
    OrchestrationStart {
        launch: OrchestrationLaunch,
    },
    /// Fork one active native run into a freshly created Git worktree Project.
    RunFork {
        fork: RunForkRequest,
    },
    ProjectCreate {
        name: String,
        root: String,
        /// Preserve the attached human's selection when creating the Project.
        #[serde(default)]
        background: bool,
    },
    /// Change the root for future launches without changing running Panes.
    ProjectDirectory {
        project: ProjectId,
        root: String,
    },
    /// Rename a project without changing its stable scope id.
    ProjectRename {
        project: ProjectId,
        name: String,
    },
    ProjectMove {
        project: ProjectId,
        direction: ProjectMoveDirection,
    },
    ProjectSwitch {
        project: ProjectId,
    },
    /// Removing a Project closes every Pane it owns, so the caller must state
    /// that a human confirmed it; an unconfirmed request is refused and the
    /// refusal is recorded as a guardrail decision.
    ProjectRemove {
        project: ProjectId,
        #[serde(default)]
        confirmed: bool,
    },
    TabCreate {
        project: ProjectId,
        #[serde(default)]
        background: bool,
    },
    /// Paste into the Tab's remembered active Pane without selecting the Tab.
    TabPaste {
        project: ProjectId,
        tab: u32,
        text: String,
        #[serde(default)]
        submit: bool,
    },
    /// Close a targeted Tab without selecting it first.
    TabClose {
        project: ProjectId,
        tab: u32,
    },
    /// Split an explicit Pane without needing to select its Project or Tab.
    PaneSplit {
        pane: PaneId,
        axis: SplitAxis,
        #[serde(default)]
        background: bool,
    },
    /// Close a targeted Pane without selecting it first.
    PaneClose {
        pane: PaneId,
    },
    TabRename {
        project: ProjectId,
        tab: u32,
        name: String,
    },
    TabMove {
        project: ProjectId,
        tab: u32,
        direction: TabMoveDirection,
    },
    HierarchyFocus {
        project: ProjectId,
        tab: u32,
        pane: Option<u32>,
    },
    AgentList,
    AgentLaunch {
        agent: String,
        target: LaunchTarget,
        /// Anchor the launch to this Pane instead of the human's selection.
        #[serde(default)]
        pane: Option<PaneId>,
        #[serde(default)]
        background: bool,
    },
    AgentFocus {
        pane: PaneId,
    },
    AgentStop {
        pane: PaneId,
    },
    /// A bulk stop closes every agent Pane in `scope`; the caller must state
    /// that a human confirmed it (see [`ControlCommand::ProjectRemove`]).
    AgentStopAll {
        scope: StopScope,
        #[serde(default)]
        confirmed: bool,
    },
    TaskList,
    /// Read a bounded page; filters apply before pagination across all Tasks.
    TaskPage {
        query: TaskQuery,
    },
    /// Pull exact detail in bounded chunks; revision protects multi-request reads.
    TaskDetail {
        id: u64,
        offset: usize,
        revision: Option<u64>,
    },
    /// Start or save through the same launch validation as New Task.
    TaskStart {
        launch: Box<TaskLaunchRequest>,
    },
    TaskNotes {
        id: u64,
        notes: String,
    },
    TaskCreate {
        title: String,
    },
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
    /// Workspace-scoped permission automation; an explicit on/off request applies immediately.
    AutoApprove {
        enabled: Option<bool>,
        /// Retained for wire compatibility; the mode toggle needs no confirmation.
        #[serde(default)]
        confirmed: bool,
    },
    WaitingList,
    WaitingAct {
        id: u64,
        action: WaitingAction,
        #[serde(default)]
        text: String,
    },
    /// Arm delegated answering for one agent Pane. Arming hands an approval
    /// capability to the supervisor, so the caller must state that a human
    /// confirmed it; an unconfirmed request is refused with
    /// `confirmation_required` (see [`ControlCommand::ProjectRemove`]).
    DelegationArm {
        pane: PaneId,
        #[serde(default)]
        confirmed: bool,
    },
    /// Stop delegated answering for one Pane.
    DelegationDisarm {
        pane: PaneId,
    },
    /// List armed delegations; an absent pane scopes to the whole Workspace.
    DelegationStatus {
        #[serde(default)]
        pane: Option<PaneId>,
    },
    /// Explain the verdict the delegate would reach for one Pane's active
    /// waiting item right now, without answering it.
    DelegationExplain {
        pane: PaneId,
    },
    OrchestrationSubmit {
        kind: OrchestrationKind,
        token: u64,
        status: SubmissionStatus,
        verdict: Option<String>,
        #[serde(default)]
        summary: String,
        #[serde(default)]
        artifacts: Vec<ArtifactClaim>,
    },
    /// Snapshot the live invocation before a detached connector reports it.
    /// This is denied on metadata-only manager endpoints.
    AgentHookContext {
        pane: PaneId,
    },
    /// Deliver provider metadata when its hook has no controlling terminal.
    /// The foreground process and invocation must still match the context.
    AgentHookReport {
        pane: PaneId,
        source_pid: i32,
        foreground_pid: i32,
        invocation: Option<u64>,
        json: String,
    },
    /// Change the active Workspace's file-tree ordering.
    FileSort {
        sort: FileSort,
    },
}

/// One request-correlated NDJSON response.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ControlResponse {
    pub version: u32,
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<ControlResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ControlError>,
}

impl ControlResponse {
    /// Build a successful response correlated to `id`.
    pub fn ok(id: u64, result: ControlResult) -> Self {
        Self {
            version: CONTROL_API_VERSION,
            id,
            result: Some(result),
            error: None,
        }
    }

    /// Build a structured failure response correlated to `id`.
    pub fn error(id: u64, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            version: CONTROL_API_VERSION,
            id,
            result: None,
            error: Some(ControlError {
                code: code.into(),
                message: message.into(),
            }),
        }
    }
}

/// Typed response payloads. New capabilities append variants without changing
/// the binary attach protocol.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ControlResult {
    /// Resource limits and recovery state observed by the serving engine.
    Doctor {
        soft_limit: u64,
        hard_limit: u64,
        pending_panes: usize,
        /// A requested repair is waiting for the ordered storage writer.
        #[serde(default)]
        storage_repair_pending: bool,
        durability_error: Option<String>,
    },
    /// Exact candidate/retained list and whether the confirmed cleanup applied.
    OverwatchPrune {
        report: overwatch::PruneReport,
    },
    /// Scoped current inventory; history is paged through TimelineQuery.
    OverwatchContext {
        workspace: String,
        sequence: u64,
        active_project: ProjectId,
        records: Vec<overwatch::Fact>,
        offset: usize,
        next_offset: Option<usize>,
        total: usize,
        truncated_text: bool,
        private_content_excluded: bool,
        tasks: usize,
        runs: usize,
    },
    /// Durable supervisor state with no private terminal content.
    Overwatch {
        state: uniterm_core::overwatch::State,
    },
    /// Registered source labels visible to the destination Project owner.
    InboxSources {
        epoch: u64,
        project: ProjectId,
        sources: Vec<String>,
    },
    /// Return a locally verified invocation credential to its trusted launcher.
    InboxCredential {
        project: ProjectId,
        token: String,
    },
    /// Attributed ephemeral messages, safe reconnect cursor and discovery guidance.
    Inbox {
        epoch: u64,
        project: ProjectId,
        author: uniterm_core::inbox::Author,
        page: uniterm_core::inbox::Page,
        id: Option<u64>,
        guidance: String,
    },
    Timeline {
        day: Box<uniterm_core::timeline::TimelineDay>,
    },
    Capabilities {
        protocol_version: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_build: Option<WorkspaceBuild>,
        capabilities: Vec<String>,
        max_frame_bytes: u32,
        max_connections: u32,
        max_queued_frames: u32,
        max_queued_requests: u32,
    },
    Workspace {
        name: String,
        sequence: u64,
        active_project: ProjectId,
        projects: Vec<ProjectInfo>,
    },
    Panes {
        workspace: String,
        panes: Vec<PaneInfo>,
    },
    PaneOutput {
        pane: PaneId,
        found: bool,
        text: String,
        truncated: bool,
    },
    PaneSent {
        pane: PaneId,
        found: bool,
        accepted: bool,
    },
    Subscribed {
        subscription: u64,
        current_sequence: u64,
    },
    Instructions {
        workspace: String,
        items: Vec<InstructionEntry>,
    },
    InstructionChanged {
        id: u64,
        found: bool,
        accepted: bool,
        items: Vec<InstructionEntry>,
    },
    Worktrees(WorktreeResult),
    Runs {
        /// Workspace that owns this graph projection.
        workspace: String,
        /// Retained runs after the requested filters are applied.
        runs: Vec<RunEntry>,
    },
    Artifacts {
        /// Workspace that owns this artifact projection.
        workspace: String,
        /// Retained artifacts after the requested filters are applied.
        artifacts: Vec<ArtifactEntry>,
    },
    OrchestrationStarted {
        run: RunId,
    },
    RunForked(RunForkResult),
    Fleet {
        entries: Vec<FleetEntry>,
        /// Last event sequence the snapshot reflects. Subscribing after it
        /// continues the snapshot with no gap and no repeated event.
        #[serde(default)]
        sequence: u64,
    },
    Tasks {
        items: Vec<TaskEntry>,
        total: usize,
        query: TaskQuery,
        revision: u64,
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
    /// Authoritative approval mode and restart policy for this Workspace.
    AutoApproval {
        enabled: bool,
        #[serde(default)]
        persist: bool,
        error: Option<String>,
    },
    Waiting {
        items: Vec<WaitingEntry>,
    },
    /// Armed delegations matching the request, with hourly budget use.
    Delegation {
        entries: Vec<DelegationEntry>,
    },
    /// The verdict the delegate would reach for a Pane's active waiting item
    /// right now, with its reason; nothing is answered.
    DelegationExplanation {
        pane: PaneId,
        found: bool,
        verdict: uniterm_core::DelegateVerdict,
    },
    Mutation {
        resource: String,
        id: Option<u64>,
        found: bool,
        accepted: bool,
    },
    OrchestrationSubmitted {
        kind: OrchestrationKind,
        token: u64,
        accepted: bool,
    },
    /// A connector may report only against this live Pane invocation.
    AgentHookContext {
        pane: PaneId,
        foreground_pid: Option<i32>,
        invocation: Option<u64>,
    },
}

/// Stable machine-readable failure returned without closing a valid connection.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ControlError {
    pub code: String,
    pub message: String,
}

/// An event frame emitted after a successful subscription response.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ControlEvent {
    pub version: u32,
    pub subscription: u64,
    pub sequence: u64,
    pub timestamp_ms: u64,
    pub workspace: String,
    pub event: serde_json::Value,
}

/// Terminal failure for an accepted subscription. The connection remains
/// usable for ordinary requests and a later subscription attempt.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ControlStreamError {
    pub version: u32,
    pub subscription: u64,
    pub code: String,
    pub message: String,
}

/// Historical resume evidence crosses the runtime seam only after an explicit request.
#[derive(Clone, Debug)]
pub struct TimelineResumeData {
    /// Capability scope follows the recorded invocation across restart/resume.
    pub manager_read_only: bool,
    pub context: uniterm_core::timeline::TimelineContext,
    pub predecessor: u64,
    pub provider: String,
    pub session_id: Option<String>,
    pub argv: Vec<String>,
}

/// Every outbound NDJSON line has an explicit frame kind.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "frame", rename_all = "snake_case")]
pub enum ControlFrame {
    Response(ControlResponse),
    Event(ControlEvent),
    StreamError(ControlStreamError),
}
