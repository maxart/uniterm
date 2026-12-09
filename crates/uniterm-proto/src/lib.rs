//! `uniterm-proto` - shared wire and channel message types.
//!
//! Two boundaries are defined here:
//!
//! 1. The **runtime boundary** ([`CoreToAgent`], [`AgentToCore`]): the typed
//!    messages passed over channels between the single-threaded `mio` core loop
//!    and the `tokio` agent runtime. This is the seam from Decision R1
//!    (`docs/01-language-decision.md`, `docs/03-system-architecture.md`). The
//!    two halves communicate *only* through these types - never shared mutable
//!    state - which is what keeps the render path lock-free.
//!
//! 2. The **client boundary** ([`ClientMessage`], [`ServerMessage`]): what a
//!    thin attach client and the server exchange over the Unix socket. Stubbed
//!    in Phase 0; serialized (serde) when the client lands in Phase 1.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use uniterm_core::AgentStatus;

/// Release identity shared by the server, client and command-line updater.
pub const BUILD_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), env!("UNITERM_VERSION_SUFFIX"));

/// Identifies the executable that answered a live control request, including
/// the protocol it can speak to an attached client.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceBuild {
    /// Includes the source revision when built outside a tagged release.
    pub version: String,
    /// Binary attach compatibility is independent of the JSON control API.
    pub wire_protocol: u32,
    /// Private handoff format understood by this engine, when activation is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_handoff: Option<u32>,
}

/// Private kernel listener and the identity of its filesystem entry. Only
/// the runtime seam carries this handle. Public control clients never do.
#[derive(Clone, Debug)]
pub struct HandoffListener {
    /// The source retains its descriptor until the engine commits.
    pub file: std::sync::Arc<std::fs::File>,
    /// Device and inode of the socket pathname at its original bind.
    pub identity: (u64, u64),
    /// Device and inode of the listening socket itself, sampled by its acceptor.
    pub socket_identity: (u64, u64),
}

/// Named scopes prevent a manager or inbox descriptor acquiring the general
/// control permissions when a new engine starts accepting its backlog.
#[derive(Clone, Debug)]
pub struct HandoffControlListeners {
    /// Owner-only endpoint with the full control vocabulary.
    pub control: HandoffListener,
    /// The optional restricted manager endpoint keeps its read-only scope.
    pub manager: Option<HandoffListener>,
    /// Invocation-restricted inbox endpoint.
    pub inbox: HandoffListener,
}

/// Ephemeral state accompanying the control sockets on the private handoff
/// channel. Its inbox bytes can contain invocation credentials and bodies.
#[derive(Clone)]
pub struct HandoffControlState {
    /// The three listener scopes retain their independently checked identities.
    pub listeners: HandoffControlListeners,
    /// Only the owning runtime interprets the versioned, Workspace-scoped inbox.
    pub inbox: std::sync::Arc<[u8]>,
    /// Native transcript identities, offsets and partially read task records.
    pub native_sessions: std::sync::Arc<[u8]>,
}

impl std::fmt::Debug for HandoffControlState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HandoffControlState")
            .field("listeners", &self.listeners)
            .field("inbox_bytes", &self.inbox.len())
            .finish()
    }
}

/// An exclusively owned replacement child is reaped on every abandoned offer.
#[derive(Debug)]
pub struct UpgradeCandidate {
    /// Taken by the incumbent only after the irrevocable commit.
    pub child: Option<std::process::Child>,
    /// Connected only to the verified child.
    #[cfg(unix)]
    pub channel: std::os::unix::net::UnixStream,
}

impl Drop for UpgradeCandidate {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub mod checkpoint;
pub mod overwatch;

pub use uniterm_core::orchestrate::RoleProviderSelection;
/// The pane identifier lives in core (the layout tree and grid model use it);
/// re-exported here so protocol users have one name for it.
pub use uniterm_core::{ArtifactId, ArtifactKind, PaneId, ProjectId, RoleId, RunId, SplitDir};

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

// ---------------------------------------------------------------------------
// Runtime boundary: core loop  ->  agent runtime
// ---------------------------------------------------------------------------

/// Messages the core loop sends to the agent runtime.
///
/// These are produced on the hot path but carry no rendering work: the core
/// recognizes a structured event (e.g. an OSC 777 envelope already flowing
/// through the VT parser) and hands it off. The agent runtime is *woken by an
/// event, never by a poll* - see `docs/03-system-architecture.md`.
#[derive(Clone, Debug, Serialize)]
pub enum CoreToAgent {
    /// Apply the human-selected message lifetime on the board-owning runtime.
    InboxRetention(uniterm_core::inbox::Retention),
    /// Replace the opt-in host theme subscription; generations reject late replies.
    OmarchyThemeWatch { enabled: bool, generation: u64 },
    /// Explicit settings request; never a background catalog poll.
    OverwatchModels {
        client: u64,
        request: u64,
        provider: String,
        search_path: Vec<String>,
        cwd: String,
        refresh: bool,
    },
    /// Read complete local-day Project evidence outside the core loop.
    OverwatchPruneRead {
        name: String,
        through: u64,
        connection: u64,
        id: u64,
        expected_sequence: Option<u64>,
        expected_date: Option<String>,
        projects: Vec<ProjectId>,
        confirmed: bool,
    },
    /// Resolve requested providers on a blocking worker, leaving mio and the
    /// ordered persistence dispatcher free to serve existing terminals.
    ResolveProviders {
        request: u64,
        search_path: Vec<String>,
        requested: Vec<Option<String>>,
    },
    /// Resolve the original native command off the core loop before spawning.
    NativeResumeResolve {
        request: u64,
        /// Existing restored Panes may wait for capacity without losing recovery.
        wait_for_slot: bool,
        provider: String,
        argv: Vec<String>,
        search_path: Vec<String>,
    },
    /// Core-authorized inbox operation; the runtime owns bodies and subscriptions.
    Inbox {
        connection: u64,
        request_id: u64,
        project: ProjectId,
        author: uniterm_core::inbox::Author,
        peer_proof: Option<String>,
        epoch: Option<u64>,
        operation: uniterm_core::inbox::Operation,
    },
    /// Global files are read only when their configuration tab is requested.
    AgentConfigQuery { client: u64 },
    /// Prepare a listed file for an explicit editor action on the runtime.
    AgentConfigEdit {
        client: u64,
        project: ProjectId,
        path: String,
        command: String,
    },
    /// Inspect only this Pane tree after a cooperative tool completion.
    DevServerDiscover { pane: PaneId, session: u32 },
    /// Install supported connectors for locally installed providers, idempotently.
    ConnectorsInstallAll {
        client: u64,
        search_path: Vec<String>,
    },
    /// Read selected-run attempt and gate evidence on the runtime worker.
    RunGraphHistory {
        name: String,
        run: RunId,
        task_id: u64,
        through: u64,
        generation: u64,
    },
    /// Build/query the history index on a blocking worker, never the core loop.
    TimelineQuery {
        name: String,
        date: String,
        filter: String,
        before: Option<u64>,
        through: u64,
        requester: TimelineRequester,
    },
    /// Resolve historical resume evidence and check its directory on the runtime.
    TimelineResume {
        name: String,
        sequence: u64,
        requester: TimelineRequester,
    },
    /// Event-driven refresh exists only while the Today surface is visible.
    TimelineWatch { enabled: bool },
    /// A pane emitted a structured OSC 777 agent event (raw JSON payload).
    OscAgentEvent { pane: PaneId, payload: String },
    /// Enable or release native prompt tails without changing identity discovery.
    TaskTrackingSet { enabled: bool },
    /// Observe native identity off the hot path, scoped to one invocation.
    AgentSessionWatch {
        pane: PaneId,
        foreground_pid: Option<i32>,
        provider: String,
        session_id: Option<String>,
        transcript_path: Option<String>,
    },
    /// A pane's PTY reached EOF; its child process is gone.
    PtyExited { pane: PaneId },
    /// A pane closed (user action).
    PaneClosed { pane: PaneId },
    /// Gather every registry provider's on-disk facts (PATH probe, connector
    /// state) for the Manage Agents snapshot. Disk work stays off the core
    /// loop; the reply is [`AgentToCore::AgentsDiskState`] tagged with the
    /// requesting client so the core can route the merged snapshot back.
    AgentsDiskQuery {
        client: u64,
        search_path: Vec<String>,
    },
    /// Install/remove a provider's notify-hook connector (a settings-file
    /// edit), then report fresh disk state like [`CoreToAgent::AgentsDiskQuery`].
    ConnectorToggle {
        agent: String,
        client: u64,
        search_path: Vec<String>,
    },
    /// Atomically persist canonical configuration text. The server already
    /// applied the parsed settings in memory; disk I/O stays on this runtime.
    ConfigSave { client: u64, text: String },
    /// Validate proposed editor commands against `$PATH` before the core
    /// commits them to the live Settings projection.
    EditorSettingsValidate {
        client: u64,
        editor: String,
        editor_rules: Vec<uniterm_core::EditorRule>,
    },
    /// Validate the selected file editor at open time. This also catches a
    /// stale or hand-edited config whose executable disappeared.
    EditorOpen {
        project: ProjectId,
        path: String,
        command: String,
    },
    /// Start an external editor after the core confirms the selected Project.
    /// Its process lifetime belongs to the runtime, without a terminal Tab.
    EditorLaunchExternal {
        project: ProjectId,
        path: String,
        command: String,
        cwd: String,
    },
    /// Persist an owned compact capture. Grapheme expansion, serialization,
    /// and filesystem I/O all stay on the runtime side of the seam.
    SnapshotSave {
        name: String,
        snapshot: Box<checkpoint::Snapshot<uniterm_core::GridCapture>>,
    },
    /// Remove the restore artifact after an intentional Workspace shutdown.
    SnapshotDelete { name: String },
    /// Append one event-log record prepared by the core projection.
    EventAppend { name: String, line: String },
    /// Follow a Workspace rename without opening files on the core loop.
    EventRename {
        request: u64,
        old: String,
        new: String,
    },
    /// Remove the durable stream after an intentional Workspace shutdown.
    EventDelete { name: String },
    /// Append one lightweight Workspace-definition event. This catalog keeps
    /// only Workspaces, Project roots, and Tabs across intentional shutdowns.
    WorkspaceCatalogAppend { name: String, line: String },
    /// Follow a Workspace rename in the durable definition catalog.
    WorkspaceCatalogRename { old: String, new: String },
    /// Read the Workspace catalog and probe sibling sockets away from the mio
    /// loop, then route the result back to the requesting attach client.
    WorkspaceCatalogQuery { client: u64 },
    /// Resolve a changed foreground command off the core loop for automatic names.
    PaneProcessName { pane: PaneId, pid: i32 },
    /// Event-driven evidence snapshot after PTY output or a foreground process
    /// group change. The runtime may inspect process metadata and provider
    /// manifests; it never receives or mutates a grid.
    PaneEvidence {
        pane: PaneId,
        foreground_pid: Option<i32>,
        /// The foreground process group changed since the previous evidence
        /// snapshot, so provider process identity must be resolved again.
        process_changed: bool,
        tail: String,
        /// The OSC 0/2 title the application last set: agent TUIs animate
        /// their busy spinner and blocked markers there, away from typed text.
        title: String,
        bound_agent: Option<String>,
    },
    /// Inspect one event-driven screen tail for local web-server announce
    /// lines. Detection and TCP liveness probes stay off the mio core loop.
    DevServerEvidence { pane: PaneId, tail: String },
    /// Seed an imported runtime before restoring its normal visibility-gated watches.
    DevServerRestore { ports: Vec<(PaneId, u16)> },
    /// Arm periodic liveness confirmation only while its Observatory surface
    /// is visible. Announce-line detection remains event-driven at all times.
    DevServerWatchSet { active: bool },
    /// Remove one server from the runtime's event-driven deduplication set
    /// after a liveness task reported it down.
    DevServerForget { pane: PaneId, port: u16 },
    /// Stop only listeners owned by this Pane's PTY session, off the core loop.
    DevServerStop {
        pane: PaneId,
        port: u16,
        detected: u64,
        session: u32,
    },
    /// Deliver an agent attention event through the operating system. Process
    /// spawning remains on the tokio side of the runtime seam.
    SystemNotification { title: String, body: String },
    /// List one file-manager directory inside a Project sandbox.
    FileList {
        project: ProjectId,
        root: String,
        directory: String,
    },
    /// Keep non-recursive event watches exactly on the expanded directories.
    FileWatchSet {
        project: ProjectId,
        root: String,
        directories: Vec<String>,
    },
    /// Enable or disable the repository-root-keyed change watcher used by the
    /// visible file manager. `None` removes the Project subscription.
    GitChangeWatchSet {
        project: ProjectId,
        root: Option<String>,
    },
    /// Open a sandboxed directory through the server host's desktop handler.
    FileManagerOpen {
        project: ProjectId,
        root: String,
        directory: String,
    },
    /// Apply one sandboxed file-manager operation.
    FileMutate {
        project: ProjectId,
        root: String,
        operation: FileOperation,
    },
    /// Validate declared orchestration artifacts outside the mio core loop.
    ArtifactValidate {
        kind: OrchestrationKind,
        task_id: u64,
        token: u64,
        project_root: String,
        expected: Vec<ArtifactClaim>,
        reported: Vec<ArtifactClaim>,
    },
    /// Replace the runtime's event-driven artifact watch set. Empty removes
    /// every artifact watch and arms no timer.
    ArtifactWatchSet { projects: Vec<ArtifactWatchProject> },
    /// Re-observe one artifact after its watched parent directory changed.
    ArtifactObserve {
        artifact: ArtifactId,
        project_root: String,
        claim: ArtifactClaim,
    },
    RelayCheckpointCreate {
        task_id: u64,
        token: u64,
        project_root: String,
    },
    RelayCheckpointRollback {
        waiting_id: u64,
        task_id: u64,
        project_root: String,
        checkpoint: String,
    },
    /// Return one neutral API response to its Tokio-owned connection.
    ControlResponse {
        connection: u64,
        response: ControlResponse,
    },
    /// Stage the attach socket and sealed Inbox while both Workspace names are locked.
    PrepareWorkspaceRename {
        old: String,
        new: String,
        socket: std::path::PathBuf,
    },
    /// Move the private control listener with an authoritative Workspace rename.
    ControlRename { workspace: String, path: String },
    /// Validate a proposed Project root off the core loop, on the host.
    ProjectDirectoryValidate { project: ProjectId, root: String },
    /// Clone on the Workspace host. The client receipt is routed by the core.
    CloneRepository {
        request: usize,
        url: String,
        root: String,
    },
    /// Run one Git-authoritative worktree operation away from the mio loop.
    WorktreeRun {
        request: u64,
        workspace: String,
        operation: WorktreeRuntimeOperation,
    },
    /// Ordered persistence barrier for a live writer handoff. No snapshot
    /// or catalog mutation is needed to acknowledge this exact cursor.
    VerifyEventCursor { workspace: String, through: u64 },
    /// Acknowledge earlier ordered storage replies before reclaiming operator descriptors.
    StorageRepairFence { request: u64 },
    /// Fence new JSON control admissions at every endpoint for a proposed
    /// engine handoff. The same transaction reopens them on rollback.
    HandoffControlAdmission {
        /// On preparation, fence ordered writes at this cursor before freezing listeners.
        through: Option<u64>,
        workspace: String,
        transaction: u64,
        pause: bool,
    },
    /// After commit the old runtime closes its paused acceptors and yields
    /// ownership of their existing pathnames to the prepared replacement.
    RelinquishHandoffControl {
        workspace: String,
        transaction: u64,
        /// A local signal for the candidate as soon as the incumbent acceptors retire.
        #[serde(skip)]
        #[cfg(unix)]
        retired: Option<std::sync::Arc<std::os::unix::net::UnixStream>>,
    },
    /// Stage an installed release without blocking the serving core loop.
    PrepareServerUpgrade {
        workspace: String,
        release: String,
        requester: usize,
    },
    /// Read one bounded page for an attached human without minting an agent credential.
    ReadInbox {
        client: usize,
        request: u64,
        project: ProjectId,
        cursor: Option<InboxReadCursor>,
    },
    /// Project the current state of bounded IDs for one opted-in attachment.
    ReadInboxDelta {
        client: usize,
        request: u64,
        project: ProjectId,
        ids: Vec<u64>,
    },
    /// Suppress reader-only core wakeups while no human has an open Inbox.
    InboxReaderInterest { client: usize, open: bool },
}

// ---------------------------------------------------------------------------
// Runtime boundary: agent runtime  ->  core loop
// ---------------------------------------------------------------------------

/// Messages the agent runtime sends back to the core loop.
///
/// The agent runtime never touches a grid directly; it asks the core to act.
/// Every variant here is applied by the core loop, which owns all grid state.
#[derive(Clone, Debug)]
pub enum AgentToCore {
    /// Host capability discovered once on the runtime, never on the render loop.
    OmarchyAvailable,
    /// One event-driven observation; invalid files retain the last good palette.
    OmarchyTheme {
        generation: u64,
        theme: Option<uniterm_core::Theme>,
        error: Option<String>,
    },
    /// Metadata for exactly one attachment and picker request.
    OverwatchModels {
        client: u64,
        request: u64,
        catalog: uniterm_core::agent_models::ModelCatalog,
    },
    /// Evidence returns to the core for current-state and confirmation checks.
    OverwatchPruneReady {
        connection: u64,
        id: u64,
        expected_sequence: Option<u64>,
        expected_date: Option<String>,
        projects: Vec<ProjectId>,
        confirmed: bool,
        result: Result<uniterm_core::timeline::TimelineDay, String>,
    },
    /// A command name is valid only while the same process group owns this Pane.
    PaneProcessName {
        pane: PaneId,
        pid: i32,
        name: Option<String>,
    },
    /// Filesystem authority for one suspended semantic launch or discovery request.
    ProvidersResolved {
        request: u64,
        entries: Vec<ProviderResolution>,
        error: Option<String>,
    },
    /// Cancel suspended control launches after their originating socket closes.
    ControlDisconnected {
        connection: u64,
    },
    /// Executable facts belong to the request generation that asked for them.
    NativeResumeResolved {
        request: u64,
        result: Result<Vec<String>, String>,
    },
    /// Bounded previews; file content never enters the durable Workspace log.
    AgentConfigFiles {
        client: u64,
        items: Vec<AgentConfigFile>,
    },
    /// Result for a global file editor, scoped to its requesting client.
    AgentConfigReady {
        client: u64,
        project: ProjectId,
        path: String,
        command: String,
        error: Option<String>,
    },
    /// Revalidate the source child before accepting asynchronous discovery.
    DevServerDiscovery {
        pane: PaneId,
        session: u32,
        ports: Vec<u16>,
    },
    /// Bounded attempt and gate evidence for one selected graph generation.
    RunGraphHistoryLoaded {
        run: RunId,
        generation: u64,
        result: Result<Vec<String>, String>,
    },
    /// Self-contained recent observations while a cold day index is being built.
    TimelinePreview {
        generation: u64,
        rows: Vec<(uniterm_core::timeline::TimelineKind, String)>,
    },
    /// A bounded immutable result for the UI or one control request.
    TimelineLoaded {
        requester: TimelineRequester,
        result: Result<uniterm_core::timeline::TimelineDay, String>,
    },
    /// Provider-owned resume facts resolved from the authoritative history.
    TimelineResumeReady {
        requester: TimelineRequester,
        result: Result<TimelineResumeData, String>,
    },
    /// A committed meaningful observation invalidated the visible day.
    TimelineChanged {
        sequence: u64,
    },
    /// Ordered rename publication completed. Only this exact acknowledgment
    /// permits the core to release ownership of the former Workspace name.
    EventRenamed {
        request: u64,
        old: String,
        new: String,
        error: Option<String>,
    },
    /// A catalog write completed. Only successful acknowledgements may enter
    /// the core's deduplication cache; failures remain eligible for retry.
    WorkspaceCatalogSaved {
        name: String,
        line: String,
        error: Option<String>,
    },
    /// Inject text into a pane as a bracketed paste (prompt delivery, answers).
    InjectText {
        pane: PaneId,
        text: String,
    },
    /// The reconciled agent status for a pane changed; redraw its badge.
    SetAgentStatus {
        pane: PaneId,
        status: AgentStatus,
    },
    /// Spawn a new pane running a command (workflow role launch, quick task).
    SpawnPane {
        command: String,
        cwd: String,
    },
    /// Surface a waiting-queue item to the human (stringly-typed for Phase 0).
    WaitingItem {
        pane: PaneId,
        summary: String,
    },
    /// Report a maintenance failure or its recovery independently of the authoritative append.
    HistoryMaintenance {
        workspace: String,
        error: Option<String>,
    },
    /// Release the sole in-flight capture after the ordered writer finishes.
    CheckpointFinished {
        workspace: String,
        sequence: u64,
        error: Option<(String, String)>,
    },
    /// Durable append or snapshot persistence failed. The core keeps the
    /// current in-memory state but must not claim a newer checkpoint exists.
    DurabilityError {
        workspace: String,
        operation: String,
        error: String,
    },
    ArtifactValidated {
        kind: OrchestrationKind,
        task_id: u64,
        token: u64,
        artifacts: Vec<ArtifactObservation>,
        error: Option<String>,
    },
    /// One or more watched artifact paths changed. The core resolves current
    /// ownership before requesting fresh filesystem facts.
    ArtifactFilesChanged {
        artifacts: Vec<ArtifactId>,
    },
    ArtifactObserved {
        artifact: ArtifactId,
        /// Root used by the worker, so moving a Project cannot apply old facts.
        project_root: String,
        observation: Option<ArtifactObservation>,
        missing: bool,
        error: Option<String>,
    },
    RelayCheckpointCreated {
        task_id: u64,
        token: u64,
        checkpoint: Option<String>,
        error: Option<String>,
    },
    RelayCheckpointRolledBack {
        waiting_id: u64,
        task_id: u64,
        checkpoint: String,
        error: Option<String>,
    },
    /// Reply to [`CoreToAgent::AgentsDiskQuery`]/[`CoreToAgent::ConnectorToggle`]:
    /// per-provider disk facts. The core merges in its own pane state (running
    /// counts) and answers the tagged client.
    AgentsDiskState {
        client: u64,
        providers: Vec<ProviderDiskState>,
        error: Option<String>,
    },
    ConfigSaved {
        client: u64,
        error: Option<String>,
    },
    /// Result of a low-frequency editor Settings validation request.
    EditorSettingsValidated {
        client: u64,
        editor: String,
        editor_rules: Vec<uniterm_core::EditorRule>,
        error: Option<String>,
    },
    /// Result of resolving an editor immediately before opening a file.
    EditorResolved {
        project: ProjectId,
        path: String,
        /// Canonical identity for reuse, preserving the requested launch path.
        canonical_path: String,
        command: String,
        /// External GUI launchers retain their own file/window policy.
        reuse_tab: bool,
        error: Option<String>,
    },
    /// Report external editor failures in Files without creating a terminal.
    EditorExternalFinished {
        project: ProjectId,
        error: Option<String>,
        /// Keep the local handoff fence until the core has consumed the final result.
        completion: std::sync::Arc<()>,
    },
    /// One or more local web servers were announced by a pane.
    DevServersDetected {
        pane: PaneId,
        servers: Vec<DetectedDevServer>,
    },
    /// A tracked local web server stopped accepting loopback connections.
    DevServerDown {
        pane: PaneId,
        port: u16,
    },
    /// Completion of a user-requested stop; stale detection generations are ignored.
    DevServerStopFinished {
        pane: PaneId,
        port: u16,
        detected: u64,
        error: Option<String>,
    },
    /// Runtime-owned native session evidence scoped to the observed process.
    AgentSessionDetected {
        pane: PaneId,
        foreground_pid: Option<i32>,
        provider: String,
        session_id: String,
        /// Owning root identity prevents queued child observations from crossing sessions.
        root_session_id: String,
        transcript_path: Option<String>,
        parent_session_id: Option<String>,
        /// Explicit native label/role metadata, never private prompt or result content.
        work_summary: Option<String>,
    },
    /// Accepted root-session work, checked again against the live invocation.
    AgentTaskObserved {
        pane: PaneId,
        foreground_pid: Option<i32>,
        provider: String,
        session_id: String,
        observation: uniterm_core::tasks::TaskObservation,
    },
    AgentDetected {
        pane: PaneId,
        foreground_pid: Option<i32>,
        /// Kernel-observed provider identity, independent of status authority.
        process_agent: Option<String>,
        agent: Option<String>,
        status: Option<AgentStatus>,
        authority: DetectionAuthority,
        evidence: String,
        provenance: DetectionProvenance,
    },
    /// A watched provider manifest changed and a validated catalog snapshot
    /// replaced the runtime's prior snapshot. The core resubmits current pane
    /// evidence so reload takes effect without waiting for new PTY output.
    ProviderManifestsReloaded,
    FileListing {
        project: ProjectId,
        /// Root captured when this work was requested, to reject stale replies.
        root: String,
        directory: String,
        entries: Vec<FileEntry>,
        /// More immediate children existed than the bounded UI projection can
        /// retain. The returned prefix remains browsable.
        truncated: bool,
        error: Option<String>,
    },
    /// A watched directory changed. The core requests a fresh listing only
    /// while the optional file rail is visible.
    FileChanged {
        project: ProjectId,
        /// Root captured when this work was requested, to reject stale replies.
        root: String,
        directory: String,
    },
    /// Desktop launch result, scoped to the directory's original Project root.
    FileManagerOpened {
        project: ProjectId,
        root: String,
        error: Option<String>,
    },
    FileMutationDone {
        project: ProjectId,
        /// Root captured when this work was requested, to reject stale replies.
        root: String,
        directory: String,
        error: Option<String>,
    },
    /// Repository change totals recomputed after the watcher debounce.
    GitChangeStats {
        project: ProjectId,
        /// Root captured when this work was requested, to reject stale replies.
        root: String,
        stats: Option<GitChangeStats>,
    },
    /// A validated NDJSON request from the Tokio-owned control socket.
    ControlRequest {
        connection: u64,
        request: ControlRequest,
    },
    /// Host filesystem validation completed for one pending directory change.
    ProjectDirectoryValidated {
        project: ProjectId,
        result: Result<String, String>,
    },
    /// The cloned checkout is ready to open, or Git failed before Project creation.
    RepositoryCloned {
        request: usize,
        result: Result<String, String>,
    },
    /// A Git worktree operation completed and is ready for core projection.
    WorktreeFinished {
        request: u64,
        result: WorktreeResult,
    },
    /// Result of [`CoreToAgent::WorkspaceCatalogQuery`].
    WorkspaceCatalogState {
        client: u64,
        entries: Vec<WorkspaceInfo>,
    },
    /// The runtime has finished all earlier ordered persistence requests.
    EventCursorVerified {
        workspace: String,
        through: u64,
        result: Result<(), String>,
    },
    /// All storage replies preceding this operator request have reached the core queue.
    StorageRepairFenced {
        request: u64,
    },
    /// The runtime completed the requested namespace transfer or preserved its source.
    WorkspaceRenamePrepared {
        old: String,
        new: String,
        result: Result<(), String>,
    },
    /// The verified child has negotiated its private bootstrap format.
    ServerUpgradePrepared {
        requester: usize,
        candidate: Result<Option<std::sync::Arc<UpgradeCandidate>>, String>,
    },
    /// The acceptors have acknowledged the requested admission state. An
    /// active connection or request leaves every endpoint serving normally.
    HandoffControlAdmissionChanged {
        transaction: u64,
        result: Result<Option<HandoffControlState>, String>,
    },
    /// Return message content only to the requesting attachment.
    InboxPage {
        client: usize,
        request: u64,
        project: ProjectId,
        posts: Vec<InboxPost>,
        parents: Vec<(u64, u64)>,
        status: InboxPageStatus,
        notice: Option<String>,
    },
    /// Sorted Projects with visible Inbox changes, coalesced before notifying readers.
    InboxReaderChanged {
        projects: std::collections::BTreeMap<ProjectId, uniterm_core::inbox::ReaderChanges>,
    },
    /// Updated visible rows or tombstones at the point of processing the subscription read.
    InboxDelta {
        client: usize,
        request: u64,
        project: ProjectId,
        delta: InboxDelta,
        notice: Option<String>,
    },
}

/// Compact working-tree totals rendered above the visible file manager.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitChangeStats {
    /// Number of tracked files changed against `HEAD`.
    pub files_changed: u32,
    /// Inserted tracked lines against `HEAD`.
    pub insertions: u32,
    /// Deleted tracked lines against `HEAD`.
    pub deletions: u32,
    /// Untracked files, excluding ignored files.
    pub untracked: u32,
}

impl GitChangeStats {
    /// Whether the compact badge has anything to show.
    pub fn has_changes(&self) -> bool {
        self.insertions != 0 || self.deletions != 0 || self.untracked != 0
    }
}

/// One immediate child returned to the integrated file manager.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    /// Modification time collected with the listing on the runtime thread.
    #[serde(default)]
    pub modified_ms: Option<u64>,
}

/// Stable file-tree order, shared by mouse, keyboard, and control commands.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileSort {
    /// Folders first, then case-insensitive name order.
    #[default]
    Name,
    /// Folders first, then newest modification time; names break ties.
    Recency,
}

impl FileSort {
    /// The label also defines the clickable header control's width.
    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "By name",
            Self::Recency => "By recency",
        }
    }

    /// Cycle the two orders without changing the file-tree scope.
    pub fn toggle(self) -> Self {
        match self {
            Self::Name => Self::Recency,
            Self::Recency => Self::Name,
        }
    }
}

/// Maximum immediate children retained for one file-manager directory.
/// Oversized directories remain browsable through this bounded prefix rather
/// than exhausting the server's memory.
pub const FILE_LISTING_LIMIT: usize = 10_000;

/// A Project-root-sandboxed file operation.
#[derive(Clone, Debug, Serialize)]
pub enum FileOperation {
    CreateFile { parent: String, name: String },
    CreateDirectory { parent: String, name: String },
    Rename { path: String, name: String },
    Delete { path: String },
}

/// One immutable PATH resolution, scoped to the request's search-path snapshot.
#[derive(Clone, Debug, Serialize)]
pub struct ProviderResolution {
    pub requested: Option<String>,
    pub resolved: Option<(String, String)>,
}

/// One registry provider's on-disk facts, gathered on the agent runtime
/// (PATH stat probes and settings reads never run on the core loop).
#[derive(Clone, Debug)]
pub struct ProviderDiskState {
    /// Registry id (e.g. "claude").
    pub id: String,
    /// Whether the CLI is on `$PATH` right now.
    pub installed: bool,
    pub connector: ConnectorStatus,
}

// ---------------------------------------------------------------------------
// Client boundary: attach client  <->  server  (Phase 0 stubs)
// ---------------------------------------------------------------------------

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
    /// `uniterm ls`. The server replies with [`ServerMessage::Info`].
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
    /// [`ServerMessage::Fleet`].
    Observatory,
    /// Request the task list; the server replies with [`ServerMessage::Tasks`].
    Tasks,
    /// Request the Manage Agents snapshot (registry + install/connector/running
    /// state); the server replies with [`ServerMessage::Agents`].
    Agents,
    /// Install or remove the provider's notify-hook connector (whichever its
    /// current state implies), then reply with a fresh [`ServerMessage::Agents`].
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
    /// reply with a fresh [`ServerMessage::Agents`]. The scope is explicit on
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
    /// with [`ServerMessage::Suggestions`] (actual Workspace Project names).
    Suggest,
    /// Task-manager actions; each is applied, logged, and answered with a
    /// fresh [`ServerMessage::Tasks`] so the open modal refreshes.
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
    /// Sent only after the server advertises support in [`SettingsSnapshot`].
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
    /// [`ServerMessage::TabMoveTargets`], so a Tab that closed or changed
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

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum OrchestrationKind {
    #[serde(rename = "workflow", alias = "Workflow")]
    Workflow,
    #[serde(rename = "relay", alias = "Relay")]
    Relay,
}

/// Provider-neutral launch vocabulary shared by interactive and automation
/// entry points. Provider ids remain opaque strings until server resolution.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OrchestrationLaunch {
    pub kind: OrchestrationKind,
    /// Required for workflows and ignored for relays.
    pub template: Option<String>,
    pub goal: String,
    /// Global fallback provider. `None` selects the first installed provider.
    pub provider: Option<String>,
    /// Explicit role choices overriding `provider`.
    #[serde(default)]
    pub role_providers: Vec<RoleProviderSelection>,
    /// Optional exact Project name or canonical root in the named Workspace.
    /// `None` selects that Workspace's active Project.
    pub project: Option<String>,
}

/// Provider-neutral request to isolate a child of one active native run.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunForkRequest {
    pub parent: RunId,
    /// Display name and source for the derived worktree branch.
    pub name: String,
    /// Absolute path that Git should create.
    pub path: String,
    /// Optional commit-ish checked out into the new branch.
    pub base: Option<String>,
}

/// Complete outcome of worktree creation plus child orchestration launch.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunForkResult {
    pub parent: RunId,
    /// Present only after the child has fresh Panes, roles, and activations.
    pub child: Option<RunId>,
    pub worktree: WorktreeResult,
}

/// One provider-neutral artifact declared by a completion submission or
/// workflow template before filesystem authority validates it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactClaim {
    /// Semantic class retained after runtime validation.
    pub kind: ArtifactKind,
    /// User-declared path, resolved only by the runtime inside its Project.
    pub path: String,
}

/// Runtime-authoritative file facts returned after canonical Project-scoped
/// validation and bounded streaming SHA-256 hashing.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactObservation {
    /// Semantic class copied from the validated claim.
    pub kind: ArtifactKind,
    /// Canonical normalized Project-relative path.
    pub path: String,
    /// Lowercase SHA-256 of the bytes read by the runtime.
    pub digest: String,
    /// Number of bytes included in `digest`.
    pub size: u64,
}

/// One current Artifact path assigned to an operating-system watch.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactWatchEntry {
    /// Stable identity returned instead of copying path metadata on events.
    pub artifact: ArtifactId,
    /// Canonical Project-relative path previously accepted by the ledger.
    pub path: String,
}

/// Complete event-driven watch ownership for one Project.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactWatchProject {
    /// Project whose root bounds every entry.
    pub project: ProjectId,
    /// Authoritative root resolved on the runtime before watch registration.
    pub root: String,
    /// Current non-superseded paths, bounded by the ledger cap.
    pub artifacts: Vec<ArtifactWatchEntry>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum SubmissionStatus {
    Done,
    NeedsInput,
    Failed,
}

/// Human action applied to one Workspace waiting item.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum WaitingAction {
    Focus,
    Answer,
    Dismiss,
    Stop,
    Resume,
    Rollback,
    /// Approve only a recognized live permission dialog.
    Approve,
}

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
    /// [`ClientMessage::Suggest`]): actual Projects in this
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
    /// Reply to [`ClientMessage::ListInfo`]: the session's window and pane counts.
    Info {
        windows: u32,
        panes: u32,
    },
    /// Reply to [`ClientMessage::Observatory`]: the fleet of agent panes, already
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
    /// Reply to [`ClientMessage::Tasks`]: the session's tasks, ordered
    /// active-first.
    Tasks {
        items: Vec<TaskEntry>,
        total: usize,
        query: TaskQuery,
        revision: u64,
    },
    /// Reply to [`ClientMessage::Agents`]: every registry provider with its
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
    },
    /// Ask the attach client to open the surface selected by an always-visible
    /// chrome button, without displaying an intermediate dropdown.
    OpenChromeAction {
        action: ChromeAction,
    },
    /// Reply to [`ClientMessage::PaneList`] with live Pane locations.
    Panes {
        workspace: String,
        panes: Vec<PaneInfo>,
    },
    /// Reply to [`ClientMessage::PaneFocus`] so automation can detect stale ids.
    PaneFocused {
        pane: PaneId,
        found: bool,
    },
    /// Reply to [`ClientMessage::HierarchyFocus`] with the stable Pane that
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
    /// Outcome of [`ClientMessage::TabMoveToProject`]. Nothing changed on error.
    TabMovedToProject {
        error: Option<String>,
    },
    /// Outcome for the initiating clone dialog, even if it was hidden.
    ProjectCloned {
        error: Option<String>,
    },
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

/// Authoritative acknowledgement from the engine that still owns this Workspace.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerActivation {
    /// A replacement engine acquired ownership.
    pub activated: bool,
    /// The build now serving the original client connection.
    pub version: String,
    /// A refusal retains the incumbent. An unchanged verified image succeeds.
    pub error: Option<String>,
}

/// One host-owned Workspace shown by the Manage Workspaces surface.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceInfo {
    pub name: String,
    pub windows: u32,
    pub panes: u32,
    pub projects: u32,
    pub running: bool,
}

/// Authority ordering for reconciled agent evidence. Higher-authority signals
/// replace lower-authority ones; permission/question grid evidence may still
/// outrank stale working evidence for safety.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum DetectionAuthority {
    Process,
    Grid,
    Log,
    Osc777,
    KernelExit,
}

/// Origin of the evidence that won agent detection reconciliation.
/// Manifest sources are ordered separately through `precedence`; cooperative
/// and kernel evidence do not come from a manifest at all.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum DetectionSource {
    None,
    Bundled,
    LastKnownGood,
    VerifiedCache,
    LocalOverride,
    Launch,
    Cooperative,
    Kernel,
}

/// Detection surfaces a provider declares. Keeping connector support distinct
/// from process-only recognition prevents a manifest from implying that
/// Uniterm can install a cooperative hook merely because it knows a binary.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum DetectionCapability {
    Process,
    Screen,
    Log,
    Connector,
}

/// Structured explanation for one reconciled detection result.
/// This is carried with the evidence across the runtime seam so the mio core
/// never reads or interprets provider manifests.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DetectionProvenance {
    pub source: DetectionSource,
    pub manifest_version: Option<String>,
    pub matched_rule: Option<String>,
    pub confidence: Option<u8>,
    pub dwell_ms: Option<u64>,
    pub precedence: u8,
    pub capabilities: Vec<DetectionCapability>,
    pub evidence_timestamp_ms: u64,
    pub invocation_pid: Option<i32>,
}

impl DetectionProvenance {
    /// Provenance for an observation that does not originate in a detection
    /// manifest, such as launch, OSC 777, or kernel process exit.
    pub fn direct(source: DetectionSource, timestamp_ms: u64, invocation_pid: Option<i32>) -> Self {
        Self {
            source,
            manifest_version: None,
            matched_rule: None,
            confidence: None,
            dwell_ms: None,
            precedence: u8::MAX,
            capabilities: Vec::new(),
            evidence_timestamp_ms: timestamp_ms,
            invocation_pid,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentDetectionInfo {
    pub pane: PaneId,
    pub project: ProjectId,
    pub tab: u32,
    pub agent: Option<String>,
    pub status: AgentStatus,
    pub authority: DetectionAuthority,
    pub evidence: String,
    pub foreground_pid: Option<i32>,
    pub provenance: DetectionProvenance,
    /// Invocation-scoped details of the live binding (empty when none).
    #[serde(default)]
    pub details: uniterm_core::AgentDetails,
    /// The answerable waiting item for this invocation, if any.
    #[serde(default)]
    pub waiting: Option<u64>,
}

/// The engine's overflow thresholds, in display cells.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TabWidths {
    pub tabs: u16,
    pub sub_tabs: u16,
}

/// Which host owns an external entry in one attachment's combined Projects rail.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CombinedProjectSource {
    /// The client's originating local Workspace.
    Local,
    /// A saved SSH Server profile and target Workspace on the client machine.
    Remote { profile_id: u64, workspace: String },
}

/// Host badge metadata painted alongside Projects from one server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CombinedServerBadge {
    /// Human-visible server label (for example `Local`, `Build`, or `Build/agents`).
    pub label: String,
    /// Optional single-grapheme icon; defaults to `●` for local or `◆` for remote.
    pub icon: Option<String>,
    /// Optional preset color name or `#rrggbb` hex value.
    pub color: Option<String>,
    /// Whether this host is the client's local machine.
    pub local: bool,
}

/// One external Project card projected into an attachment's combined sidebar.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CombinedProjectEntry {
    pub source: CombinedProjectSource,
    pub project: ProjectId,
    pub name: String,
    pub detail: String,
    pub attention: u32,
    pub badge: CombinedServerBadge,
}

/// Attachment-local combined Projects rail projection.
///
/// The attached server injects its own live Projects between `before` and
/// `after`, tagged with `current`, so card positions stay stable across host
/// switches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CombinedProjectsView {
    pub current: CombinedServerBadge,
    pub before: Vec<CombinedProjectEntry>,
    pub after: Vec<CombinedProjectEntry>,
}

/// A change to one or both strips preserves concurrent edits to the other strip.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TabWidthPatch {
    pub tabs: Option<u16>,
    pub sub_tabs: Option<u16>,
}

impl SettingsPatch {
    /// Legacy servers and clients use the unextended frame for ordinary edits.
    pub fn encode_apply(self) -> Vec<u8> {
        let widths = self.tab_widths;
        let combined_projects = self.combined_projects;
        let message = ClientMessage::SettingsApply(self);
        if let Some(combined) = combined_projects {
            encode_frame(&(message, widths, Some(combined)))
        } else if widths != TabWidthPatch::default() {
            encode_frame(&(message, widths))
        } else {
            encode_frame(&message)
        }
    }
}

impl SettingsSnapshot {
    /// Append supported extensions after the entire legacy reply so older clients
    /// still read the correct saved flag and error from the same frame.
    pub fn encode_reply(self, saved: bool, error: Option<String>) -> Vec<u8> {
        let widths = self.tab_widths;
        let combined_projects = self.combined_projects;
        let tab_move = self.can_move_tabs_between_projects;
        let clone = self.can_clone_project;
        let message = ServerMessage::Settings {
            settings: Box::new(self),
            saved,
            error,
        };
        match (widths, combined_projects) {
            (Some(widths), Some(combined)) if clone => {
                encode_frame(&(message, widths, combined, tab_move, clone))
            }
            (Some(widths), Some(combined)) if tab_move => {
                encode_frame(&(message, widths, combined, tab_move))
            }
            (Some(widths), Some(combined)) => encode_frame(&(message, widths, combined)),
            (Some(widths), None) => encode_frame(&(message, widths)),
            (None, _) => encode_frame(&message),
        }
    }
}

/// Editable Settings fields. Optional values make the wire format forward
/// compatible and let one interaction update exactly one row.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SettingsPatch {
    /// Change the retention of Project inbox conversations.
    pub inbox_retention: Option<uniterm_core::inbox::Retention>,
    /// Follow native host palette events only when this server runs on Omarchy.
    pub follow_omarchy_theme: Option<bool>,
    pub theme: Option<String>,
    pub status: Option<bool>,
    pub status_top: Option<bool>,
    /// Align main Project Tabs and stack labels without changing their geometry.
    pub tab_label_alignment: Option<String>,
    /// Sent after the complete protocol-37 SettingsApply payload.
    #[serde(skip)]
    pub tab_widths: TabWidthPatch,
    /// Opt-in combined local/remote Projects rail; sent in the SettingsApply trailer.
    #[serde(skip)]
    pub combined_projects: Option<bool>,
    /// Enable the native orchestration graph explicitly.
    pub run_graph: Option<bool>,
    pub sidebar: Option<bool>,
    pub sidebar_width: Option<u16>,
    pub file_sidebar: Option<bool>,
    pub file_sidebar_width: Option<u16>,
    pub notification_delivery: Option<String>,
    pub notify_completion: Option<bool>,
    pub notification_sound: Option<String>,
    pub notification_sound_file: Option<String>,
    pub focus_follows_mouse: Option<bool>,
    /// Hold a Pane's screen still while a text selection is in progress.
    pub freeze_on_select: Option<bool>,
    /// Copy a drag selection to the clipboard when the mouse is released.
    pub copy_on_select: Option<bool>,
    pub confirm_close: Option<bool>,
    pub confirm_tab_close: Option<bool>,
    pub scrollback_limit: Option<usize>,
    pub restore: Option<bool>,
    /// Persist the connector refresh policy.
    pub auto_update_connectors: Option<bool>,
    /// Install missing connectors for locally available agent CLIs.
    pub auto_install_connectors: Option<bool>,
    /// Opt in to context-derived Tab labels.
    pub auto_tab_names: Option<bool>,
    pub auto_track_tasks: Option<bool>,
    /// Opt in to searching Tabs and agents within the current Workspace.
    pub switcher_enabled: Option<bool>,
    /// Maximum concurrently active native workflows and relays.
    pub guardrail_max_active_runs: Option<u16>,
    /// Maximum role Panes reserved by active native runs.
    pub guardrail_max_role_panes: Option<u16>,
    /// Maximum workflow or relay iterations captured at launch.
    pub guardrail_max_iterations: Option<u32>,
    /// Elapsed-time waiting boundary expressed in whole minutes.
    pub guardrail_max_elapsed_minutes: Option<u64>,
    /// Semicolon-separated exact Project names or stored roots.
    pub guardrail_allowed_projects: Option<String>,
    pub editor: Option<String>,
    /// Semicolon-separated `extension=command` overrides from Settings.
    pub editor_rules: Option<String>,
    /// Retain the last Workspace approval mode on restart; does not enable it.
    pub persist_auto_approve: Option<bool>,
    /// Independently control automatic trust of the owning Project directory.
    pub auto_trust_projects: Option<bool>,
}

/// Server-authoritative Settings projection and schema choices.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SettingsSnapshot {
    /// Current Inbox retention choice for this host.
    pub inbox_retention: uniterm_core::inbox::Retention,
    /// Host capability, also authoritative for remote clients' Settings controls.
    pub omarchy_available: bool,
    /// Requested follow preference; ineligible hosts never activate it.
    pub follow_omarchy_theme: bool,
    /// Fully resolved host colors, including custom overrides.
    pub effective_theme: uniterm_core::Theme,
    /// Last watcher/read error; transient errors preserve the last valid palette.
    pub theme_follow_error: Option<String>,
    pub theme: String,
    pub themes: Vec<String>,
    pub status: bool,
    pub status_top: bool,
    /// Current Project Tab label alignment: left, center, or right.
    pub tab_label_alignment: String,
    /// Present when the serving engine supports independent Tab minimums.
    #[serde(skip)]
    pub tab_widths: Option<TabWidths>,
    /// Present when the serving engine supports the opt-in combined Projects rail.
    #[serde(skip)]
    pub combined_projects: Option<bool>,
    /// Advertised independently of the combined Projects rail so an older host
    /// never receives an unsupported cross-Project Tab move request.
    #[serde(skip)]
    pub can_move_tabs_between_projects: bool,
    /// True when the host accepts the clone-and-open Project request.
    #[serde(skip)]
    pub can_clone_project: bool,
    /// Whether the native orchestration graph is enabled.
    pub run_graph: bool,
    pub sidebar: bool,
    pub sidebar_width: u16,
    pub file_sidebar: bool,
    pub file_sidebar_width: u16,
    pub notification_delivery: String,
    pub notification_deliveries: Vec<String>,
    pub notify_completion: bool,
    pub notification_sound: String,
    pub notification_sounds: Vec<String>,
    pub notification_sound_file: String,
    pub focus_follows_mouse: bool,
    /// Hold a Pane's screen still while a text selection is in progress.
    pub freeze_on_select: bool,
    /// Copy a drag selection to the clipboard when the mouse is released.
    pub copy_on_select: bool,
    pub confirm_close: bool,
    pub confirm_tab_close: bool,
    pub scrollback_limit: usize,
    pub restore: bool,
    /// Whether existing connectors refresh when their bundled definitions change.
    pub auto_update_connectors: bool,
    /// Install missing connectors for locally available agent CLIs.
    pub auto_install_connectors: bool,
    /// Whether unnamed Tabs follow their observed context.
    pub auto_tab_names: bool,
    pub auto_track_tasks: bool,
    /// Whether Find Tabs and Agents can be opened.
    pub switcher_enabled: bool,
    /// Maximum concurrently active native workflows and relays.
    pub guardrail_max_active_runs: u16,
    /// Maximum role Panes reserved by active native runs.
    pub guardrail_max_role_panes: u16,
    /// Maximum workflow or relay iterations captured at launch.
    pub guardrail_max_iterations: u32,
    /// Elapsed-time waiting boundary expressed in whole minutes.
    pub guardrail_max_elapsed_minutes: u64,
    /// Semicolon-separated exact Project names or stored roots.
    pub guardrail_allowed_projects: String,
    pub editor: String,
    /// Semicolon-separated `extension=command` overrides for editing.
    pub editor_rules: String,
    /// Whether Workspace approval mode survives restart.
    pub persist_auto_approve: bool,
    /// Whether complete trust dialogs for the Project root are accepted.
    pub auto_trust_projects: bool,
}

/// The reach of a bulk agent action. The session is the workspace unit today;
/// finer scopes ride the same field, so adding one is additive, not a wire
/// migration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopScope {
    /// Every Project, Tab, and Pane in this Workspace.
    Workspace,
    /// Every Tab and Pane owned by one Project.
    Project(ProjectId),
    /// One Tab (0-based ordinal within the active Project).
    Tab(u32),
    /// Compatibility spelling for older clients. New clients send Workspace.
    Session,
    /// Compatibility spelling for older clients. New clients send Tab.
    Window(u32),
}

/// One Project in a Workspace projection. Tabs are counted within the
/// project, never by their mutable global storage index.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectInfo {
    pub id: ProjectId,
    pub name: String,
    pub root: String,
    pub tabs: u32,
    pub panes: u32,
    pub active: bool,
    pub attention: u32,
    /// Durable Git worktree provenance when Uniterm created this Project.
    pub worktree: Option<WorktreeRegistration>,
}

/// Durable identity of a Git worktree owned by one Uniterm Project.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeRegistration {
    /// Stable Workspace-scoped owner used for every later mutation.
    pub project: ProjectId,
    /// Display name captured from the owning Project projection.
    pub project_name: String,
    /// Canonical primary worktree reported first by Git's porcelain list.
    pub repository: String,
    /// Canonical path created for this linked worktree.
    pub path: String,
    /// Short local branch name captured after creation.
    pub branch: String,
    /// Commit checked out when Uniterm registered the worktree.
    pub created_head: String,
}

/// One human or automation operation over the worktree resource lifecycle.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum WorktreeOperation {
    /// Inspect every registered worktree in the current Workspace.
    List,
    /// Create and register one linked worktree and its Project.
    Add {
        /// Display name and source for the derived `uniterm/<name>` branch.
        name: String,
        /// Any path inside the repository; Git resolves its primary worktree.
        repository: String,
        /// Absolute path that Git should create.
        path: String,
        /// Optional commit-ish checked out into the new branch.
        base: Option<String>,
    },
    /// Revalidate and switch to one worktree Project.
    Open { project: ProjectId },
    /// Remove one worktree through Git before forgetting its Project.
    Remove {
        project: ProjectId,
        /// Permit Git to discard dirty files; the human CLI separately confirms.
        force: bool,
    },
    /// Forget only a worktree that Git proves absent or prunable.
    Cleanup { project: ProjectId },
}

/// Internal runtime form after the core has resolved Workspace-scoped ids.
#[derive(Clone, Debug, Serialize)]
pub enum WorktreeRuntimeOperation {
    /// Perform the blocking Git creation for one already allocated Project id.
    Add {
        registration: WorktreeRegistration,
        base: Option<String>,
    },
    /// Compensate a Git creation that the core could not register as a live
    /// Project. This is internal and never expands the public command surface.
    RollbackAdd { registration: WorktreeRegistration },
    /// Inspect or mutate registrations already resolved by the owning core.
    Inspect {
        action: WorktreeAction,
        registrations: Vec<WorktreeRegistration>,
        force: bool,
    },
}

/// Stable operation label returned by binary and NDJSON clients.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeAction {
    /// Fresh resource inspection.
    List,
    /// Git creation followed by Project registration.
    Add,
    /// Revalidated Project selection.
    Open,
    /// Git removal followed by Project removal.
    Remove,
    /// Stale Git prune followed by Project removal.
    Cleanup,
}

/// Git-authoritative state of one registered worktree.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeState {
    /// Git reports the linked worktree and its path exists.
    Active,
    /// Git no longer reports the registered path.
    Missing,
    /// Git reports an administrative entry eligible for prune.
    Prunable,
}

/// One freshly inspected resource returned to callers.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeEntry {
    /// Durable Uniterm provenance for the inspected resource.
    pub registration: WorktreeRegistration,
    /// Current Git-authoritative lifecycle state.
    pub state: WorktreeState,
    /// Current short branch, which may differ from the creation branch.
    pub current_branch: Option<String>,
    /// Current commit reported by the worktree porcelain record.
    pub head: Option<String>,
    /// Whether tracked or untracked changes make default removal unsafe.
    pub dirty: bool,
}

/// Complete outcome of one lifecycle operation.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeResult {
    /// Semantic operation that produced this result.
    pub action: WorktreeAction,
    /// Whether both Git and any required Project projection change succeeded.
    pub accepted: bool,
    /// Human-readable refusal or failure without hiding returned inspection data.
    pub error: Option<String>,
    /// Fresh Git-authoritative resources relevant to the operation.
    pub items: Vec<WorktreeEntry>,
}

/// One live Pane and its stable location in the Workspace hierarchy.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PaneInfo {
    /// Stable Pane id accepted by [`ClientMessage::PaneFocus`].
    pub id: PaneId,
    /// Stable id of the owning Project.
    pub project: ProjectId,
    /// Human-readable owning Project name.
    pub project_name: String,
    /// 1-based Tab ordinal within the owning Project.
    pub tab: u32,
    /// Human-readable Tab name, including the generated numbered fallback.
    pub tab_name: String,
    /// 1-based Pane ordinal within the Tab's current layout traversal.
    pub pane: u32,
    /// Whether this is the Workspace's currently focused Pane.
    pub active: bool,
    /// Anchor Pane of the parent Tab, if this Tab belongs to a stack.
    pub stack_parent: Option<PaneId>,
    /// Current arrangement, independent of Pane traversal ordinals.
    pub layout_mode: uniterm_core::layout::PaneLayout,
}

/// One navigation target built from existing authoritative Workspace state.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SwitcherEntry {
    /// Stable target and current hierarchy, never a mutable display ordinal.
    pub pane: PaneInfo,
    /// Last cooperatively observed working directory.
    pub cwd: String,
    /// Cached repository branch, without triggering a Git scan.
    pub branch: String,
    /// Provider identity when a live agent owns the Pane.
    pub agent: String,
    /// Reconciled status, rather than an output-volume guess.
    pub status: String,
    /// Bounded recent visible text for an on-demand preview.
    pub preview: String,
}

/// Lightweight durable Workspace state used after an intentional stop.
///
/// Terminal content, commands, agents, processes, and detected servers are
/// deliberately absent. Reviving this definition creates fresh shell Panes
/// in each Tab's remembered split layout at its Project root.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceDefinition {
    pub version: u32,
    pub active_project: ProjectId,
    /// Whether the Agents rail includes every Project instead of only active.
    #[serde(default = "WorkspaceDefinition::default_scope_workspace")]
    pub agent_scope_workspace: bool,
    /// Whether Web Servers includes every Project instead of only active.
    #[serde(default = "WorkspaceDefinition::default_scope_workspace")]
    pub server_scope_workspace: bool,
    /// File ordering survives both clean stop and crash recovery.
    #[serde(default)]
    pub file_sort: FileSort,
    pub projects: Vec<WorkspaceProjectDefinition>,
}

impl WorkspaceDefinition {
    // Old catalogs without a saved choice use the same scope as new Workspaces.
    // Explicit saved false values still restore the user's Project selection.
    const fn default_scope_workspace() -> bool {
        true
    }

    pub const VERSION: u32 = 2;

    const LEGACY_SINGLE_PANE_VERSION: u32 = 1;

    pub fn is_valid(&self) -> bool {
        matches!(
            self.version,
            Self::LEGACY_SINGLE_PANE_VERSION | Self::VERSION
        ) && !self.projects.is_empty()
            && self.projects.iter().all(|project| {
                !project.tabs.is_empty() && project.tabs.iter().all(|tab| tab.layout.is_valid())
            })
    }

    pub fn tab_count(&self) -> usize {
        self.projects.iter().map(|project| project.tabs.len()).sum()
    }
}

/// State-directory child containing append-only Workspace definition logs.
pub const WORKSPACE_CATALOG_DIR: &str = "workspaces";

/// Maximum byte length of a Workspace name used in socket and state paths.
/// Keeping this short leaves room under macOS's small Unix-socket path limit.
pub const MAX_WORKSPACE_NAME_BYTES: usize = 64;

/// Machine config key used by every front end to choose the Workspace used
/// when no explicit name is supplied.
pub const DEFAULT_WORKSPACE_KEY: &str = "default-workspace";

/// Why a Workspace name cannot safely become a socket or state-file key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceNameError {
    Empty,
    TooLong,
    SurroundingWhitespace,
    UnsafeCharacter,
    TraversalComponent,
}

impl std::fmt::Display for WorkspaceNameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            WorkspaceNameError::Empty => "must not be empty",
            WorkspaceNameError::TooLong => "must be at most 64 bytes",
            WorkspaceNameError::SurroundingWhitespace => "must not start or end with whitespace",
            WorkspaceNameError::UnsafeCharacter => {
                "may contain only ASCII letters, digits, '.', '-', and '_'"
            }
            WorkspaceNameError::TraversalComponent => "must not be '.' or '..'",
        };
        f.write_str(message)
    }
}

impl std::error::Error for WorkspaceNameError {}

/// Validate the one canonical Workspace identity accepted at every path boundary.
/// Restricting the alphabet prevents separators and platform-specific path tricks.
pub fn validate_workspace_name(name: &str) -> Result<(), WorkspaceNameError> {
    if name.is_empty() {
        return Err(WorkspaceNameError::Empty);
    }
    if name.len() > MAX_WORKSPACE_NAME_BYTES {
        return Err(WorkspaceNameError::TooLong);
    }
    if name != name.trim() {
        return Err(WorkspaceNameError::SurroundingWhitespace);
    }
    if matches!(name, "." | "..") {
        return Err(WorkspaceNameError::TraversalComponent);
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(WorkspaceNameError::UnsafeCharacter);
    }
    Ok(())
}

/// Keep Git's normal host credentials and repository transports. In particular,
/// input from a form must never select an executable remote helper or a Git option.
pub fn validate_clone_url(url: &str) -> Result<(), &'static str> {
    let invalid = "Enter an HTTPS, SSH or Git repository URL, an SSH host:path, or an absolute repository path";
    if url.is_empty()
        || url.len() > 8192
        || url.starts_with('-')
        || url.chars().any(char::is_control)
    {
        return Err(invalid);
    }
    if url.starts_with('/') || url.starts_with("~/") {
        return Ok(());
    }
    if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "https" | "http" | "ssh" | "git" | "file") || rest.is_empty() {
            return Err(invalid);
        }
        // Git persists the original address as remote.origin.url. A signed
        // web link can also leak its query through the suggested Project name.
        if matches!(scheme, "http" | "https") && rest.contains(['?', '#']) {
            return Err("Use the repository clone URL without a query or fragment");
        }
        let host = rest.split('/').next().unwrap_or_default();
        if scheme != "file"
            && (host.rsplit('@').next().unwrap_or("").is_empty()
                || rest.chars().any(char::is_whitespace))
        {
            return Err(invalid);
        }
        if let Some((login, _)) = host.rsplit_once('@') {
            if scheme != "ssh" || login.contains(':') {
                return Err("Use a repository URL without embedded credentials and configure Git authentication on the Workspace host");
            }
        }
        return Ok(());
    }
    // Git reads a leading `[` or any `@[` as a bracketed SSH host, so these
    // forms are judged by the address rule alone and never as `host:path`.
    if url.starts_with('[') || url.contains("@[") {
        return if scp_ipv6_address(url) {
            Ok(())
        } else {
            Err(invalid)
        };
    }
    if let Some((host, path)) = url.split_once(':') {
        // A bracketed host belongs to the address rule above alone, so a
        // malformed one is refused here. The path may still hold brackets.
        if !host.is_empty()
            && !host.contains(['/', '[', ']'])
            && !host.chars().any(char::is_whitespace)
            && !path.is_empty()
            && !path.starts_with(':')
        {
            return Ok(());
        }
    }
    Err(invalid)
}

/// Git's SSH `[address]:path` form with an optional `user@`. The first colon
/// is inside the brackets, so the plain `host:path` rule cannot read it. Only
/// a literal IPv6 address is accepted there: the brackets never carry a port,
/// an option or a remote helper name.
fn scp_ipv6_address(url: &str) -> bool {
    let rest = match url.split_once("@[") {
        Some((user, rest)) => {
            let plain = |c: char| !c.is_whitespace() && !matches!(c, ':' | '/' | '@' | '[');
            if user.is_empty() || !user.chars().all(plain) {
                return false;
            }
            rest
        }
        None => match url.strip_prefix('[') {
            Some(rest) => rest,
            None => return false,
        },
    };
    rest.split_once("]:").is_some_and(|(address, path)| {
        address.parse::<std::net::Ipv6Addr>().is_ok() && !path.is_empty() && !path.starts_with(':')
    })
}

#[cfg(test)]
mod clone_url_tests {
    use super::validate_clone_url;

    #[test]
    fn scp_style_ipv6_is_accepted_with_and_without_a_user() {
        for url in [
            "[::1]:repo.git",
            "[2001:db8::7]:/srv/git/team/widgets.git",
            "git@[2001:db8::7]:team/widgets.git",
            "deploy.bot@[fe80::1]:path with spaces/r",
            "[::ffff:192.0.2.1]:r",
            // Brackets stay legal in the remote path of either form.
            "[::1]:team/[archive]/r.git",
            "git@code.example:team/[archive]/r.git",
            "code.example:[r]",
        ] {
            assert!(validate_clone_url(url).is_ok(), "{url}");
        }
    }

    #[test]
    fn bracketed_forms_that_are_not_an_address_and_a_path_stay_refused() {
        for url in [
            "[::1]",
            "[::1]:",
            "[::1]::helper",
            "[]:repo",
            "[host]:repo",
            "[host:22]:repo",
            "[bad:addr]:repo",
            "[bad]:repo",
            "bad]:repo",
            "git@[bad:addr]:repo",
            "git@[bad]:repo",
            "git@bad]:repo",
            "[::1]x:repo",
            "host:secret@[::1]:repo",
            "git@host:team/a@[::1]:repo",
            "x[::1]:repo",
            "[::1%eth0]:repo",
            "[-oProxyCommand=x]:repo",
            "[::1]repo",
            "[::1:repo",
            "@[::1]:repo",
            "user:secret@[::1]:repo",
            "us er@[::1]:repo",
            "a/b@[::1]:repo",
            "a@b@[::1]:repo",
            "-u@[::1]:repo",
            "ext::sh@[::1]:repo",
            "[::1]:repo\narg",
        ] {
            assert!(validate_clone_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn ordinary_addresses_and_refusals_are_unchanged() {
        for url in [
            "https://github.com/o/r.git",
            "http://code.example/r",
            "ssh://git@gitlab.com:2222/o/r.git",
            "ssh://git@[::1]:2222/o/r.git",
            "git://code.example/r",
            "git@code.example:o/r.git",
            "code.example:r",
            "file:///tmp/repo",
            "/path with spaces/repo",
            "~/src/repo",
        ] {
            assert!(validate_clone_url(url).is_ok(), "{url}");
        }
        for url in [
            "",
            "relative/repo",
            "--upload-pack=other",
            "-oProxyCommand=x:repo",
            "ext::sh -c id",
            "fd::3",
            "helper::https://host/r",
            "foreign://untrusted/a",
            "https://user:token@host/repo",
            "https://token@host/repo",
            "ssh://user:secret@host/repo",
            "https://host/r.git?signature=example",
            "https://host/r.git#fragment",
            "https://host/\narg",
            "host name:repo",
            "host::repo",
            ":repo",
            "host:",
        ] {
            assert!(validate_clone_url(url).is_err(), "{url}");
        }
    }
}

/// Read the last valid default Workspace assignment from config text.
/// Invalid hand-edited names are ignored before they can reach a path boundary.
pub fn configured_default_workspace(text: &str) -> Option<String> {
    text.lines().rev().find_map(|raw| {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let (key, value) = line.split_once('=')?;
        if key.trim() != DEFAULT_WORKSPACE_KEY {
            return None;
        }
        let value = value
            .trim()
            .split_once(" #")
            .map_or(value.trim(), |(value, _)| value.trim())
            .trim_matches('"');
        validate_workspace_name(value)
            .is_ok()
            .then(|| value.to_string())
    })
}

/// Replace every default Workspace assignment with one canonical value while
/// retaining comments, unknown keys, and all unrelated settings.
pub fn merge_default_workspace(text: &str, name: &str) -> String {
    let mut output = String::new();
    let mut replaced = false;
    for raw in text.lines() {
        let is_preference = raw
            .split_once('=')
            .is_some_and(|(key, _)| key.trim() == DEFAULT_WORKSPACE_KEY);
        if is_preference {
            if !replaced {
                output.push_str(DEFAULT_WORKSPACE_KEY);
                output.push_str(" = ");
                output.push_str(name);
                output.push('\n');
                replaced = true;
            }
        } else {
            output.push_str(raw);
            output.push('\n');
        }
    }
    if !replaced {
        if !output.is_empty() && !output.ends_with("\n\n") {
            output.push('\n');
        }
        output.push_str(DEFAULT_WORKSPACE_KEY);
        output.push_str(" = ");
        output.push_str(name);
        output.push('\n');
    }
    output
}

/// Encode a Workspace name as a path-safe, reversible UTF-8 hex key.
pub fn workspace_catalog_key(name: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut key = String::with_capacity(name.len() * 2);
    for byte in name.as_bytes() {
        key.push(HEX[(byte >> 4) as usize] as char);
        key.push(HEX[(byte & 0x0f) as usize] as char);
    }
    key
}

/// Decode a path-safe Workspace catalog key back to its original name.
pub fn workspace_name_from_catalog_key(key: &str) -> Option<String> {
    if key.is_empty() || !key.len().is_multiple_of(2) {
        return None;
    }
    let mut bytes = Vec::with_capacity(key.len() / 2);
    for pair in key.as_bytes().chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        bytes.push(((hi << 4) | lo) as u8);
    }
    String::from_utf8(bytes).ok()
}

/// One remembered Project, including its root and ordered Tabs.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceProjectDefinition {
    pub id: ProjectId,
    pub name: String,
    pub root: String,
    /// Worktree provenance survives a clean stop without retaining Pane state.
    #[serde(default)]
    pub worktree: Option<WorktreeRegistration>,
    pub active_tab: usize,
    pub tabs: Vec<WorkspaceTabDefinition>,
}

/// One remembered Tab. A missing name retains the ordinary numbered label.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceTabDefinition {
    /// Keep the secondary row for the original stack member after its children close.
    #[serde(default)]
    pub stack_expanded: bool,

    /// Project-relative parent ordinal, independent of restored Pane ids.
    #[serde(default)]
    pub parent_tab: Option<u32>,
    /// Pane arrangement independent of the remembered split tree.
    #[serde(default)]
    pub layout_mode: uniterm_core::layout::PaneLayout,

    pub name: Option<String>,
    /// Anonymous split geometry. Each leaf becomes one fresh shell Pane.
    #[serde(default)]
    pub layout: WorkspaceLayoutDefinition,
}

/// Pane-free split geometry retained across an intentional Workspace stop.
///
/// Leaves carry no process, terminal content, working directory, or Pane id.
/// Split ratios use fixed-point ten-thousandths so catalog JSON remains stable
/// and exactly comparable without serializing floating-point values.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum WorkspaceLayoutDefinition {
    /// One fresh shell Pane.
    #[default]
    Pane,
    /// Two child layouts separated in `dir`.
    Split {
        dir: SplitDir,
        /// Fraction assigned to `first`, in ten-thousandths.
        first_ratio: u16,
        first: Box<WorkspaceLayoutDefinition>,
        second: Box<WorkspaceLayoutDefinition>,
    },
}

impl WorkspaceLayoutDefinition {
    /// Maximum fresh Panes one remembered Tab may create during restore.
    pub const MAX_PANES: usize = 64;

    /// Count anonymous Pane leaves, rejecting malformed or excessive trees.
    pub fn pane_count(&self) -> Option<usize> {
        match self {
            WorkspaceLayoutDefinition::Pane => Some(1),
            WorkspaceLayoutDefinition::Split {
                first_ratio,
                first,
                second,
                ..
            } => {
                if !(1..10_000).contains(first_ratio) {
                    return None;
                }
                let panes = first.pane_count()?.checked_add(second.pane_count()?)?;
                (panes <= Self::MAX_PANES).then_some(panes)
            }
        }
    }

    /// Whether the tree can safely be recreated as fresh Panes.
    pub fn is_valid(&self) -> bool {
        self.pane_count().is_some()
    }
}

/// A Desktop Workspace reduced to the durable hierarchy Uniterm CLI can
/// faithfully recreate. Runtime processes, Pane contents, and layouts are
/// deliberately absent.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportedWorkspace {
    pub source_id: String,
    pub projects: Vec<ImportedProject>,
}

/// One imported Project and its fresh Tabs.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportedProject {
    pub source_id: String,
    pub name: String,
    pub root: String,
    pub tabs: Vec<ImportedTab>,
}

/// A Tab needs only its optional user-given name. The target creates one fresh
/// shell Pane at the owning Project root.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportedTab {
    pub name: Option<String>,
}

/// Whether an import replaces only a freshly-created bootstrap hierarchy or
/// adds missing Projects and Tabs without modifying existing ones.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum WorkspaceImportMode {
    Fresh,
    Merge,
}

/// Where the Manage Agents modal starts an agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LaunchTarget {
    /// Type the launch command into the focused pane's shell.
    CurrentPane,
    /// Split a new pane in the active window (the New Task pattern).
    NewPane,
    /// Open a new window (tab) running the agent.
    NewWindow,
    /// A new child Tab under the launch anchor, preserving background focus.
    NewStack,
}

/// Connector (notify-hook) state for one provider, shown in Manage Agents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectorStatus {
    /// The provider's notify hook is installed; OSC 777 status flows live.
    Installed,
    /// The provider supports a notify hook but it is not installed.
    NotInstalled,
    /// This provider has no notify hook to install (status via fallbacks).
    Unsupported,
    /// Our hook is installed but differs from what this build would write,
    /// so newer signals (for example notification details) are missing.
    /// Refreshed by the saved update policy or `ut agent connector install AGENT`.
    Outdated,
}

/// One provider row in the Manage Agents snapshot.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentInfo {
    /// Registry id (e.g. "claude").
    pub id: String,
    /// Display name (e.g. "Claude Code").
    pub name: String,
    /// The CLI command that launches it.
    pub command: String,
    /// Whether the CLI is on `$PATH` right now.
    pub installed: bool,
    pub connector: ConnectorStatus,
    /// How many panes in this session are running this agent.
    pub running: u32,
}

/// One provider-neutral task launch, shared by the TUI and control API.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TaskLaunchRequest {
    pub prompt: String,
    pub agent: Option<String>,
    pub project: Option<String>,
    pub workflow: Option<String>,
    pub relay: bool,
    pub role_providers: Vec<RoleProviderSelection>,
    pub options: TaskLaunchOptions,
}

/// Explicit optional launch choices shared by human and automation clients.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TaskLaunchOptions {
    pub save: bool,
    pub target: Option<LaunchTarget>,
    pub model: Option<String>,
    pub profile: Option<String>,
    pub source_task: Option<u64>,
}

/// Provider-declared options, never inferred from a provider name by the UI.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskProviderOptions {
    pub id: String,
    pub model: bool,
    pub profile: bool,
}

/// Maximum summaries returned by either the attach or control protocol.
pub const TASK_PAGE_SIZE: usize = 32;
/// Pull-based detail keeps any one reply below transport backpressure limits.
pub const TASK_DETAIL_CHUNK_SIZE: usize = 32 * 1024;

/// Global task filtering precedes pagination so older records remain reachable.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(default)]
pub struct TaskQuery {
    /// Echoed generation lets a client discard replies to superseded searches.
    pub generation: u64,
    /// Keep this selection visible when live sorting moves it to another page.
    pub selected: Option<u64>,
    pub offset: usize,
    pub search: String,
    /// Zero is all, one active, two planned, three finished.
    pub filter: u8,
    pub project_only: bool,
    pub recent: bool,
}

/// A byte range from one JSON-encoded TaskEntry; no durable text is truncated.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskDetailChunk {
    pub id: u64,
    pub offset: usize,
    pub total: usize,
    pub revision: u64,
    pub bytes: Vec<u8>,
    /// True when the completed transfer should open a new-task draft.
    pub compose: bool,
}

/// One task in the task-management snapshot.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskEntry {
    pub id: u64,
    pub title: String,
    pub status: uniterm_core::TaskStatus,
    /// Free-form notes shown in the task manager's detail pane.
    pub notes: String,
    pub context: uniterm_core::tasks::TaskContext,
    pub updated: u64,
    pub project_name: Option<String>,
    pub active_project: bool,
    pub run: Option<RunEntry>,
    pub agents: Vec<FleetEntry>,
    pub artifacts: Vec<ArtifactEntry>,
    pub waiting: Vec<WaitingEntry>,
}

/// One agent pane in the Observatory fleet snapshot.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FleetEntry {
    /// Agent id (e.g. "claude").
    pub agent: String,
    pub status: AgentStatus,
    pub pane_id: PaneId,
    pub project: ProjectId,
    pub project_name: String,
    /// 1-based Tab ordinal within the Project.
    pub tab: u32,
    pub tab_name: String,
    /// 1-based window and pane ordinals, for locating the pane.
    pub window: u32,
    pub pane: u32,
    pub authority: DetectionAuthority,
    pub evidence: String,
    /// Active native run and role for this Pane, when it owns the live turn.
    pub run: Option<RunId>,
    pub role: Option<RoleId>,
    pub role_name: Option<String>,
    /// Invocation-scoped session, notification, permission, and loop details
    /// (`docs/06-agentic-supervision.md`).
    #[serde(default)]
    pub details: uniterm_core::AgentDetails,
    /// The answerable waiting item for this invocation, if any.
    #[serde(default)]
    pub waiting: Option<u64>,
    /// Delegated answering is armed for this Pane's current invocation.
    #[serde(default)]
    pub delegated: bool,
}

/// One role in a run-graph inspection response.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunRoleEntry {
    /// Stable role identity.
    pub id: RoleId,
    /// Provider-neutral role name.
    pub name: String,
    /// Stable Pane reserved for this role.
    pub pane: PaneId,
    /// Provider registry identity selected for this role.
    pub provider: String,
    /// Latest public activation, whether live or closed.
    pub activation: Option<uniterm_core::RunActivation>,
}

/// One native run with direct parent, child, Pane, and role relationships.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunEntry {
    /// Stable run identity.
    pub id: RunId,
    /// Delegating run, or `None` for a root.
    pub parent: Option<RunId>,
    /// Retained children in creation order.
    pub children: Vec<RunId>,
    /// Project that owns the run's effects.
    pub project: ProjectId,
    /// Provider-neutral orchestration shape.
    pub kind: uniterm_core::RunKind,
    /// Durable Task associated with this run.
    pub task_id: u64,
    /// Bounded human-readable task title.
    pub title: String,
    /// Current lifecycle state.
    pub status: uniterm_core::RunStatus,
    /// Terminal summary, when the run has closed.
    pub outcome: Option<String>,
    /// Stable Panes reserved by the run.
    pub panes: Vec<PaneId>,
    /// Roles in orchestration order.
    pub roles: Vec<RunRoleEntry>,
}

/// Wire projection of one retained typed artifact record.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactEntry {
    /// Stable Artifact identity.
    pub id: ArtifactId,
    /// Canonical Project owner.
    pub project: ProjectId,
    /// Run that produced the observation.
    pub producer_run: RunId,
    /// Role that produced the observation.
    pub producer_role: RoleId,
    /// Provider-neutral semantic class.
    pub kind: ArtifactKind,
    /// Canonical normalized Project-relative path.
    pub path: String,
    /// Lowercase SHA-256 digest of the last available observation.
    pub digest: String,
    /// Bytes represented by `digest`.
    pub size: u64,
    /// Current availability or replacement state.
    pub status: uniterm_core::ArtifactStatus,
    /// Prior identity at the same path, when retained.
    pub supersedes: Option<ArtifactId>,
}

/// Wire projection of one active human-attention item.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WaitingEntry {
    pub id: u64,
    pub pane: PaneId,
    pub kind: uniterm_core::WaitingKind,
    pub summary: String,
    pub agent: Option<String>,
    /// None for a Workspace-owned assistant outside the Project hierarchy.
    pub project: Option<ProjectId>,
    pub project_name: String,
    pub tab: u32,
}

/// Wire projection of one armed delegation.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DelegationEntry {
    pub pane: PaneId,
    pub agent: String,
    /// Invocation the arm is scoped to; answers never leak across it.
    #[serde(default)]
    pub invocation: Option<i32>,
    /// Milliseconds timestamp of the arm, for audit display.
    pub armed_at_ms: u64,
    /// Approvals typed within the current hourly window.
    pub answers_used: u16,
    /// Approvals still permitted within the current hourly window.
    /// Meaningless while `unlimited` is set.
    pub answers_remaining: u16,
    /// Reserved for wire compatibility; per-pane delegation is always bounded.
    #[serde(default)]
    pub unlimited: bool,
}

/// Wire projection of one queued human instruction.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstructionEntry {
    pub id: u64,
    pub pane: PaneId,
    pub invocation: i32,
    pub author: uniterm_core::InstructionAuthor,
    pub created_sequence: u64,
    pub policy: uniterm_core::InstructionPolicy,
    pub state: uniterm_core::InstructionState,
    pub text: String,
    pub agent: Option<String>,
    /// None for a Workspace-owned assistant outside the Project hierarchy.
    pub project: Option<ProjectId>,
    pub project_name: String,
    pub tab: u32,
}

/// A normalized local server match produced by the runtime-side detector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedDevServer {
    pub label: String,
    pub url: String,
    pub port: u16,
}

/// One live local web server in the Workspace-scoped Observatory projection.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DevServerEntry {
    pub label: String,
    pub url: String,
    pub port: u16,
    pub pane_id: PaneId,
    pub project: ProjectId,
    pub project_name: String,
    pub project_root: String,
    pub tab: u32,
    pub tab_name: String,
    pub pane: u32,
}

// ---------------------------------------------------------------------------
// Frame codec: length-prefixed messages over a byte stream (the Unix socket).
// ---------------------------------------------------------------------------

/// Compatibility version for the client/server wire vocabulary.
///
/// Local clients normally come from the same installed binary. SSH bridges
/// check this explicitly before exposing a remote socket so mismatched bincode
/// enums fail with a useful error instead of corrupting the terminal stream.
pub const WIRE_PROTOCOL_VERSION: u32 = 37;

/// Opt into extended Inbox replies using the existing opaque request ID. Earlier
/// engines echo the entire ID and return the original page format.
pub const INBOX_LIVE_REQUEST: u64 = 1 << 63;

/// Reader understands the remote author variant in page and delta replies.
pub const INBOX_PEER_REQUEST: u64 = 1 << 62;

/// A bounded projection of the current visible state for changed IDs in one Project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxDelta {
    pub posts: Vec<InboxPost>,
    pub parents: Vec<(u64, u64)>,
    pub removed: Vec<u64>,
}

/// Resume within the posts that existed when the human opened this Project.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxReadCursor {
    pub after: u64,
    pub through: u64,
}

/// Complete a bounded read only when the earlier pages still contain live posts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InboxPageStatus {
    More(InboxReadCursor),
    /// Number of retained posts up to the read's original upper bound.
    Complete {
        retained: usize,
    },
}

/// Attributed identity on the binary attach protocol. A Pane and invocation identify an agent together.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InboxAuthor {
    Human,
    Agent { pane: PaneId, invocation: u64 },
    Peer(Box<uniterm_core::inbox::PeerAuthor>),
}

impl From<&uniterm_core::inbox::Author> for InboxAuthor {
    fn from(author: &uniterm_core::inbox::Author) -> Self {
        match *author {
            uniterm_core::inbox::Author::Human => Self::Human,
            uniterm_core::inbox::Author::Agent { pane, invocation } => {
                Self::Agent { pane, invocation }
            }
            uniterm_core::inbox::Author::Peer(ref peer) => Self::Peer(peer.clone()),
        }
    }
}

/// Read-only message content for the human reader.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxPost {
    pub id: u64,
    pub thread: u64,
    pub author: InboxAuthor,
    pub to: Option<InboxAuthor>,
    pub task: Option<u64>,
    pub created_ms: u64,
    pub kind: uniterm_core::inbox::Kind,
    pub body: String,
    pub claimed_by: Option<InboxAuthor>,
}

/// Cap for trusted server replies, including full terminal repaints.
pub const MAX_SERVER_FRAME: u32 = 8 * 1024 * 1024;

/// Tighter cap for untrusted client control frames received by the server.
/// This still admits the tested 1 MiB paste path while bounding imports and abuse.
pub const MAX_CLIENT_FRAME: u32 = 2 * 1024 * 1024;

/// Encode a message as a length-prefixed frame: `[len: u32 big-endian][payload]`.
pub fn encode_frame<M: Serialize>(msg: &M) -> Vec<u8> {
    let payload = bincode::serialize(msg).expect("serialize message");
    let len = payload.len() as u32;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&payload);
    out
}

/// Accumulates bytes from chunked socket reads and yields whole messages.
///
/// mio hands us arbitrary-sized reads, so a message may arrive split across
/// several reads or several messages in one read. This buffers until a full
/// frame is present, then decodes it.
pub struct FrameDecoder {
    buf: Vec<u8>,
    offset: usize,
    max_frame: u32,
    failed: Option<FrameError>,
}

impl Default for FrameDecoder {
    fn default() -> Self {
        Self {
            buf: Vec::new(),
            offset: 0,
            max_frame: MAX_SERVER_FRAME,
            failed: None,
        }
    }
}

impl FrameDecoder {
    pub fn new() -> Self {
        FrameDecoder::default()
    }

    /// Construct a decoder with a direction-specific payload limit.
    pub fn with_max_frame(max_frame: u32) -> Self {
        Self {
            max_frame: max_frame.max(1),
            ..Self::default()
        }
    }

    /// Append freshly read bytes without ever growing beyond the configured cap.
    /// A limit violation is remembered and returned by the next [`Self::decode`].
    pub fn push(&mut self, data: &[u8]) {
        if self.failed.is_some() {
            return;
        }
        if self.offset != 0 {
            self.buf.drain(..self.offset);
            self.offset = 0;
        }
        let max_buffer = self.max_frame as usize + 4;
        let Some(new_len) = self.buf.len().checked_add(data.len()) else {
            self.failed = Some(FrameError::BufferOverflow(usize::MAX));
            return;
        };
        if new_len > max_buffer {
            self.failed = Some(FrameError::BufferOverflow(new_len));
            return;
        }
        self.buf.extend_from_slice(data);
        if self.buf.len() >= 4 {
            let len = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
            if len > self.max_frame {
                self.failed = Some(FrameError::Oversized(len));
            }
        }
    }

    /// Bytes still owned by a healthy decoder when transferring a connection.
    /// A connection with a fatal framing error must be retired by its owner.
    pub fn pending_bytes(&self) -> Result<&[u8], FrameError> {
        self.failed
            .map_or_else(|| Ok(&self.buf[self.offset..]), Err)
    }

    /// Decode the next complete message, if one is fully buffered.
    /// Returns `Err` only on a corrupt frame (oversized length or bad payload).
    pub fn decode<M: DeserializeOwned>(&mut self) -> Result<Option<M>, FrameError> {
        self.decode_payload(|payload| bincode::deserialize(payload))
    }

    /// Protocol 37 readers ignore trailing bytes. Keep Settings extensions after
    /// the complete original message, including the save receipt and error.
    pub fn decode_server(&mut self) -> Result<Option<ServerMessage>, FrameError> {
        self.decode_payload(|payload| {
            let mut message = bincode::deserialize(payload)?;
            if matches!(message, ServerMessage::Settings { .. }) {
                let mut tail = settings_extensions(payload, &message)?;
                if let ServerMessage::Settings { settings, .. } = &mut message {
                    settings.tab_widths = next_extension(&mut tail)?;
                    settings.combined_projects = next_extension(&mut tail)?;
                    settings.can_move_tabs_between_projects =
                        next_extension(&mut tail)?.unwrap_or(false);
                    settings.can_clone_project = next_extension(&mut tail)?.unwrap_or(false);
                }
            }
            Ok(message)
        })
    }

    /// Decode Settings edits from either generation on the existing socket.
    pub fn decode_client(&mut self) -> Result<Option<ClientMessage>, FrameError> {
        self.decode_payload(|payload| {
            let mut message = bincode::deserialize(payload)?;
            if matches!(message, ClientMessage::SettingsApply(_)) {
                let mut tail = settings_extensions(payload, &message)?;
                if let ClientMessage::SettingsApply(patch) = &mut message {
                    patch.tab_widths = next_extension(&mut tail)?.unwrap_or_default();
                    patch.combined_projects = next_extension(&mut tail)?.flatten();
                }
            }
            Ok(message)
        })
    }

    fn decode_payload<M>(
        &mut self,
        parse: impl FnOnce(&[u8]) -> bincode::Result<M>,
    ) -> Result<Option<M>, FrameError> {
        if let Some(error) = self.failed.take() {
            self.buf.clear();
            self.offset = 0;
            return Err(error);
        }
        let pending = &self.buf[self.offset..];
        if pending.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes([pending[0], pending[1], pending[2], pending[3]]);
        if len > self.max_frame {
            return Err(FrameError::Oversized(len));
        }
        let total = 4 + len as usize;
        if pending.len() < total {
            return Ok(None); // wait for more bytes
        }
        let msg = parse(&pending[4..total]).map_err(|_| FrameError::Corrupt)?;
        self.offset += total;
        if self.offset == self.buf.len() {
            self.buf.clear();
            self.offset = 0;
        }
        Ok(Some(msg))
    }
}

// Only Settings frames pay to locate their optional suffixes. Legacy peers read
// exactly the original payload and the frame length skips the extensions.
fn settings_extensions<'a, M: Serialize>(
    payload: &'a [u8],
    message: &M,
) -> bincode::Result<&'a [u8]> {
    let size = bincode::serialized_size(message)? as usize;
    payload.get(size..).ok_or_else(|| {
        bincode::ErrorKind::Custom("invalid Settings extension offset".into()).into()
    })
}

fn next_extension<T: DeserializeOwned>(tail: &mut &[u8]) -> bincode::Result<Option<T>> {
    if tail.is_empty() {
        Ok(None)
    } else {
        bincode::deserialize_from(tail).map(Some)
    }
}

/// A frame-decoding error. Both variants are fatal for the connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    Oversized(u32),
    BufferOverflow(usize),
    Corrupt,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_overwatch_records_default_to_provider_model() {
        use uniterm_core::overwatch::{Operation, State};
        let mut old = serde_json::to_value(State::default()).unwrap();
        old.as_object_mut().unwrap().remove("model");
        old.as_object_mut().unwrap().remove("effort");
        old.as_object_mut().unwrap().remove("model_mode");
        let restored = serde_json::from_value::<State>(old).unwrap();
        assert_eq!(restored.model, None);
        assert_eq!(restored.effort, None);
        assert_eq!(restored.model_mode, None);
        let operation: Operation = serde_json::from_str(
            r#"{"configure":{"provider":"codex","project":null,"manage":false}}"#,
        )
        .unwrap();
        assert!(matches!(
            operation,
            Operation::Configure { model: None, .. }
        ));
    }

    #[test]
    fn overwatch_operations_round_trip_on_binary_and_json_transports() {
        use uniterm_core::overwatch::Operation;
        for operation in [
            Operation::Enable,
            Operation::Disable,
            Operation::Models { request: 7 },
            Operation::Selection {
                provider: "codex".into(),
                model: Some("gpt-6-luna".into()),
                effort: Some("medium".into()),
            },
            Operation::Configure {
                provider: "any-provider".into(),
                model: None,
                project: Some(ProjectId(1)),
                manage: false,
            },
        ] {
            let frame = encode_frame(&ClientMessage::Overwatch {
                operation: operation.clone(),
            });
            let mut decoder = FrameDecoder::new();
            decoder.push(&frame);
            let Some(ClientMessage::Overwatch { operation: decoded }) = decoder.decode().unwrap()
            else {
                panic!("missing Overwatch operation");
            };
            assert_eq!(decoded, operation);
            let json = serde_json::to_string(&operation).unwrap();
            assert_eq!(serde_json::from_str::<Operation>(&json).unwrap(), operation);
        }
    }

    #[test]
    fn workspace_scope_defaults_only_apply_when_no_choice_was_saved() {
        let mut catalog = serde_json::json!({
            "version": 2, "active_project": 1, "projects": []
        });
        let defaults: WorkspaceDefinition = serde_json::from_value(catalog.clone()).unwrap();
        assert!(defaults.agent_scope_workspace);
        assert!(defaults.server_scope_workspace);
        for (agents, servers) in [(false, true), (true, false), (false, false)] {
            catalog["agent_scope_workspace"] = agents.into();
            catalog["server_scope_workspace"] = servers.into();
            let saved: WorkspaceDefinition = serde_json::from_value(catalog.clone()).unwrap();
            assert_eq!(saved.agent_scope_workspace, agents);
            assert_eq!(saved.server_scope_workspace, servers);
        }
    }

    fn wire_variant<T: Serialize>(value: &T) -> u32 {
        let bytes = bincode::serialize(value).unwrap();
        u32::from_le_bytes(bytes[..4].try_into().unwrap())
    }

    #[test]
    fn frame_round_trips() {
        let msg = ClientMessage::Input(b"hello".to_vec());
        let bytes = encode_frame(&msg);
        let mut dec = FrameDecoder::new();
        dec.push(&bytes);
        let out: ClientMessage = dec.decode().unwrap().unwrap();
        assert!(matches!(out, ClientMessage::Input(v) if v == b"hello"));
    }

    #[test]
    fn timeline_ancestry_and_carryovers_round_trip() {
        use uniterm_core::timeline::{TimelineContext, TimelineDay, TimelineEntry, TimelineKind};
        let entry = TimelineEntry {
            work_summary: Some("Repair auth".into()),
            sequence: 12,
            timestamp_ms: 123,
            context: TimelineContext::default(),
            invocation: None,
            provider: "test".into(),
            session_id: Some("child".into()),
            parent_session_id: Some("parent".into()),
            parent_invocation: Some(7),
            kind: TimelineKind::Agent,
            summary: "Child session observed".into(),
        };
        let day = TimelineDay {
            entries: vec![entry.clone()],
            active_agents: vec![entry],
            active_agents_truncated: true,
            ..Default::default()
        };
        let mut decoder = FrameDecoder::new();
        decoder.push(&encode_frame(&day));
        assert_eq!(decoder.decode::<TimelineDay>().unwrap().unwrap(), day);
        let mut legacy = serde_json::to_value(&day).unwrap();
        let object = legacy.as_object_mut().unwrap();
        object.remove("active_agents");
        object.remove("active_agents_truncated");
        object["entries"][0]
            .as_object_mut()
            .unwrap()
            .remove("parent_session_id");
        object["entries"][0]
            .as_object_mut()
            .unwrap()
            .remove("work_summary");
        let decoded: TimelineDay = serde_json::from_value(legacy).unwrap();
        assert!(decoded.active_agents.is_empty());
        assert!(!decoded.active_agents_truncated);
        assert_eq!(decoded.entries[0].parent_session_id, None);
        assert_eq!(decoded.entries[0].work_summary, None);
    }

    #[test]
    fn tab_width_patch_preserves_protocol_37_and_legacy_receivers() {
        let patch = SettingsPatch {
            tab_widths: TabWidthPatch {
                tabs: None,
                sub_tabs: Some(37),
            },
            ..Default::default()
        };
        let mut decoder = FrameDecoder::new();
        let extended = patch.clone().encode_apply();
        decoder.push(&extended);
        assert!(
            matches!(decoder.decode_client().unwrap(), Some(ClientMessage::SettingsApply(actual)) if actual == patch)
        );
        decoder.push(&extended);
        assert!(
            matches!(decoder.decode::<ClientMessage>().unwrap(), Some(ClientMessage::SettingsApply(actual)) if actual == SettingsPatch::default())
        );
        decoder.push(&encode_frame(&ClientMessage::SettingsApply(
            SettingsPatch::default(),
        )));
        assert!(
            matches!(decoder.decode_client().unwrap(), Some(ClientMessage::SettingsApply(actual)) if actual == SettingsPatch::default())
        );
    }

    #[test]
    fn combined_projects_settings_and_wire_messages_preserve_protocol_37() {
        assert_eq!(WIRE_PROTOCOL_VERSION, 37);
        let patch = SettingsPatch {
            tab_widths: TabWidthPatch {
                tabs: Some(12),
                sub_tabs: None,
            },
            combined_projects: Some(true),
            ..Default::default()
        };
        let mut decoder = FrameDecoder::new();
        let encoded = patch.clone().encode_apply();
        decoder.push(&encoded);
        assert!(
            matches!(decoder.decode_client().unwrap(), Some(ClientMessage::SettingsApply(actual)) if actual == patch)
        );
        // Legacy receivers still decode the core SettingsApply message cleanly.
        decoder.push(&encoded);
        assert!(
            matches!(decoder.decode::<ClientMessage>().unwrap(), Some(ClientMessage::SettingsApply(actual)) if actual == SettingsPatch::default())
        );
        // Only combined_projects set also round-trips without altering tab_widths.
        let toggle_only = SettingsPatch {
            combined_projects: Some(false),
            ..Default::default()
        };
        decoder.push(&toggle_only.clone().encode_apply());
        assert!(
            matches!(decoder.decode_client().unwrap(), Some(ClientMessage::SettingsApply(actual)) if actual == toggle_only)
        );

        let view = CombinedProjectsView {
            current: CombinedServerBadge {
                label: "Local".into(),
                icon: None,
                color: None,
                local: true,
            },
            before: Vec::new(),
            after: vec![CombinedProjectEntry {
                source: CombinedProjectSource::Remote {
                    profile_id: 2,
                    workspace: "agents".into(),
                },
                project: ProjectId(5),
                name: "api".into(),
                detail: "~/src/api".into(),
                attention: 1,
                badge: CombinedServerBadge {
                    label: "Build".into(),
                    icon: Some("★".into()),
                    color: Some("amber".into()),
                    local: false,
                },
            }],
        };
        decoder.push(&encode_frame(&ClientMessage::CombinedProjects(Some(
            view.clone(),
        ))));
        assert!(matches!(
            decoder.decode_client().unwrap(),
            Some(ClientMessage::CombinedProjects(Some(actual))) if actual == view
        ));
        // Tab moves between Projects are appended to the same vocabulary.
        decoder.push(&encode_frame(&ClientMessage::TabMoveTargets {
            clicked: true,
            request: 9,
        }));
        assert!(matches!(
            decoder.decode_client().unwrap(),
            Some(ClientMessage::TabMoveTargets {
                clicked: true,
                request: 9
            })
        ));
        decoder.push(&encode_frame(&ClientMessage::TabMoveToProject {
            pane: PaneId(7),
            from: ProjectId(1),
            project: ProjectId(2),
        }));
        assert!(matches!(
            decoder.decode_client().unwrap(),
            Some(ClientMessage::TabMoveToProject {
                pane: PaneId(7),
                from: ProjectId(1),
                project: ProjectId(2),
            })
        ));
        let offer = ServerMessage::TabMoveTargets {
            request: 9,
            source: Some(TabMoveSource {
                pane: PaneId(7),
                project: ProjectId(1),
                label: "2:build".into(),
                children: 1,
            }),
            projects: vec![TabMoveDestination {
                project: ProjectId(2),
                name: "docs".into(),
                root: "/tmp".into(),
            }],
            error: None,
        };
        decoder.push(&encode_frame(&offer));
        assert!(matches!(
            decoder.decode_server().unwrap(),
            Some(ServerMessage::TabMoveTargets { request: 9, source: Some(source), projects, error: None })
                if source.pane == PaneId(7) && projects.len() == 1
        ));
        decoder.push(&encode_frame(&ServerMessage::TabMovedToProject {
            error: Some("gone".into()),
        }));
        assert!(matches!(
            decoder.decode_server().unwrap(),
            Some(ServerMessage::TabMovedToProject { error: Some(_) })
        ));
        decoder.push(&encode_frame(&ServerMessage::CombinedProjectSelect {
            source: CombinedProjectSource::Remote {
                profile_id: 2,
                workspace: "agents".into(),
            },
            project: ProjectId(5),
        }));
        assert!(matches!(
            decoder.decode_server().unwrap(),
            Some(ServerMessage::CombinedProjectSelect {
                source: CombinedProjectSource::Remote {
                    profile_id: 2,
                    ref workspace,
                },
                project: ProjectId(5),
            }) if workspace == "agents"
        ));
    }

    #[test]
    fn tab_label_alignment_settings_round_trip_on_protocol_32() {
        assert_eq!(WIRE_PROTOCOL_VERSION, 37);
        for alignment in uniterm_core::TabLabelAlignment::ALL {
            let patch = SettingsPatch {
                tab_label_alignment: Some(alignment.name().into()),
                ..Default::default()
            };
            let mut decoder = FrameDecoder::new();
            decoder.push(&encode_frame(&ClientMessage::SettingsApply(patch.clone())));
            assert!(
                matches!(decoder.decode::<ClientMessage>().unwrap().unwrap(),
                ClientMessage::SettingsApply(actual) if actual == patch)
            );
        }
    }

    #[test]
    fn guardrail_settings_round_trip_on_current_wire_protocol() {
        assert_eq!(WIRE_PROTOCOL_VERSION, 37);
        let bytes = encode_frame(&ClientMessage::SettingsApply(SettingsPatch {
            guardrail_max_active_runs: Some(4),
            guardrail_max_role_panes: Some(12),
            guardrail_max_iterations: Some(5),
            guardrail_max_elapsed_minutes: Some(90),
            guardrail_allowed_projects: Some("api; /work/web".into()),
            ..SettingsPatch::default()
        }));
        let mut decoder = FrameDecoder::new();
        decoder.push(&bytes);
        assert!(matches!(
            decoder.decode::<ClientMessage>().unwrap().unwrap(),
            ClientMessage::SettingsApply(SettingsPatch {
                guardrail_max_active_runs: Some(4),
                guardrail_max_role_panes: Some(12),
                guardrail_max_iterations: Some(5),
                guardrail_max_elapsed_minutes: Some(90),
                guardrail_allowed_projects: Some(ref selectors),
                    ..
            }) if selectors == "api; /work/web"
        ));
    }

    #[test]
    fn delegation_surface_round_trips_on_both_protocols() {
        assert_eq!(WIRE_PROTOCOL_VERSION, 37);

        // Binary attach protocol mirrors.
        let bytes = encode_frame(&ClientMessage::DelegationArm { pane: PaneId(7) });
        let mut decoder = FrameDecoder::new();
        decoder.push(&bytes);
        assert!(matches!(
            decoder.decode::<ClientMessage>().unwrap().unwrap(),
            ClientMessage::DelegationArm { pane: PaneId(7) }
        ));

        let entry = DelegationEntry {
            pane: PaneId(7),
            agent: "claude".into(),
            invocation: Some(3),
            armed_at_ms: 42,
            answers_used: 2,
            answers_remaining: 28,
            unlimited: false,
        };
        decoder.push(&encode_frame(&ServerMessage::Delegation {
            entries: vec![entry.clone()],
            error: None,
        }));
        assert!(matches!(
            decoder.decode::<ServerMessage>().unwrap().unwrap(),
            ServerMessage::Delegation { entries, error: None } if entries == vec![entry.clone()]
        ));

        // The explain reply carries a verdict, and the verdict must decode
        // over bincode: serde's internally-tagged enums cannot (they need
        // `deserialize_any`), which once dropped every explain reply.
        for verdict in [
            uniterm_core::DelegateVerdict::Allow,
            uniterm_core::DelegateVerdict::Withhold {
                reason: "the hourly answer budget is exhausted; re-arm to resume".into(),
            },
        ] {
            decoder.push(&encode_frame(&ServerMessage::DelegationExplained {
                pane: PaneId(7),
                found: true,
                verdict: verdict.clone(),
            }));
            assert!(matches!(
                decoder.decode::<ServerMessage>().unwrap().unwrap(),
                ServerMessage::DelegationExplained { pane: PaneId(7), found: true, verdict: decoded } if decoded == verdict
            ));
        }

        // NDJSON control protocol.
        let request = ControlRequest {
            version: CONTROL_API_VERSION,
            id: 9,
            workspace: "Work".into(),
            command: ControlCommand::DelegationArm {
                pane: PaneId(7),
                confirmed: true,
            },
        };
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(
            serde_json::from_str::<ControlRequest>(&json).unwrap(),
            request
        );
        assert!(json.contains("\"delegation_arm\""));

        let explanation = ControlResult::DelegationExplanation {
            pane: PaneId(7),
            found: true,
            verdict: uniterm_core::DelegateVerdict::Withhold {
                reason: "no delegation-allow rule matches".into(),
            },
        };
        let response = ControlResponse::ok(9, explanation);
        let json = serde_json::to_string(&response).unwrap();
        assert_eq!(
            serde_json::from_str::<ControlResponse>(&json).unwrap(),
            response
        );
        assert!(json.contains("\"delegation_explanation\""));
        assert!(json.contains("\"withhold\""));

        let response = ControlResponse::ok(
            9,
            ControlResult::Delegation {
                entries: vec![entry],
            },
        );
        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("\"delegation\""));
        assert_eq!(
            serde_json::from_str::<ControlResponse>(&json).unwrap(),
            response
        );

        for command in [
            ControlCommand::DelegationDisarm { pane: PaneId(7) },
            ControlCommand::DelegationStatus { pane: None },
            ControlCommand::DelegationExplain { pane: PaneId(7) },
        ] {
            let request = ControlRequest {
                version: CONTROL_API_VERSION,
                id: 1,
                workspace: "W".into(),
                command,
            };
            let json = serde_json::to_string(&request).unwrap();
            assert_eq!(
                serde_json::from_str::<ControlRequest>(&json).unwrap(),
                request
            );
        }
        for (bytes, expected) in [
            (
                encode_frame(&ClientMessage::DelegationDisarm { pane: PaneId(7) }),
                "disarm",
            ),
            (
                encode_frame(&ClientMessage::DelegationStatus {
                    pane: Some(PaneId(7)),
                }),
                "status",
            ),
            (
                encode_frame(&ClientMessage::DelegationExplain { pane: PaneId(7) }),
                "explain",
            ),
        ] {
            let mut decoder = FrameDecoder::new();
            decoder.push(&bytes);
            let decoded = decoder.decode::<ClientMessage>().unwrap().unwrap();
            let matched = matches!(
                (expected, decoded),
                (
                    "disarm",
                    ClientMessage::DelegationDisarm { pane: PaneId(7) }
                ) | (
                    "status",
                    ClientMessage::DelegationStatus {
                        pane: Some(PaneId(7))
                    }
                ) | (
                    "explain",
                    ClientMessage::DelegationExplain { pane: PaneId(7) }
                )
            );
            assert!(matched, "{expected} mirror must round-trip");
        }
    }

    #[test]
    fn direct_pane_attach_roles_round_trip_on_the_binary_stream() {
        let bytes = encode_frame(&ClientMessage::PaneAttach {
            pane: PaneId(7),
            role: PaneAttachRole::Takeover,
        });
        let mut decoder = FrameDecoder::new();
        decoder.push(&bytes);
        assert!(matches!(
            decoder.decode::<ClientMessage>().unwrap().unwrap(),
            ClientMessage::PaneAttach {
                pane: PaneId(7),
                role: PaneAttachRole::Takeover,
            }
        ));
    }

    #[test]
    fn remote_workspace_catalog_and_project_result_round_trip() {
        let mut decoder = FrameDecoder::new();
        decoder.push(&encode_frame(&ClientMessage::WorkspaceList));
        assert!(matches!(
            decoder.decode::<ClientMessage>().unwrap(),
            Some(ClientMessage::WorkspaceList)
        ));

        decoder.push(&encode_frame(&ServerMessage::Workspaces {
            current: "Work".into(),
            entries: vec![WorkspaceInfo {
                name: "Work".into(),
                windows: 3,
                panes: 5,
                projects: 2,
                running: true,
            }],
        }));
        assert!(matches!(
            decoder.decode::<ServerMessage>().unwrap(),
            Some(ServerMessage::Workspaces { current, entries })
                if current == "Work" && entries[0].panes == 5
        ));

        decoder.push(&encode_frame(&ServerMessage::ProjectCreated {
            error: Some("missing remote folder".into()),
        }));
        assert!(matches!(
            decoder.decode::<ServerMessage>().unwrap(),
            Some(ServerMessage::ProjectCreated { error: Some(error) })
                if error == "missing remote folder"
        ));
    }

    #[test]
    fn run_inspection_round_trips_on_binary_and_handwritten_json() {
        let request = ClientMessage::RunList {
            project: Some(ProjectId(7)),
            active_only: true,
        };
        let bytes = encode_frame(&request);
        let mut decoder = FrameDecoder::new();
        decoder.push(&bytes);
        assert!(matches!(
            decoder.decode::<ClientMessage>().unwrap(),
            Some(ClientMessage::RunList {
                project: Some(ProjectId(7)),
                active_only: true,
            })
        ));

        let control = ControlRequest {
            version: CONTROL_API_VERSION,
            id: 3,
            workspace: "work".into(),
            command: ControlCommand::RunList {
                project: Some(ProjectId(7)),
                active_only: true,
            },
        };
        let json = serde_json::to_value(control).unwrap();
        assert_eq!(json["method"], "run_list");
        assert_eq!(json["params"]["project"], 7);
        assert_eq!(json["params"]["active_only"], true);
    }

    #[test]
    fn artifact_inspection_round_trips_on_binary_and_handwritten_json() {
        let request = ClientMessage::ArtifactList {
            project: Some(ProjectId(7)),
            run: Some(RunId(8)),
            include_superseded: true,
        };
        let bytes = encode_frame(&request);
        let mut decoder = FrameDecoder::new();
        decoder.push(&bytes);
        assert!(matches!(
            decoder.decode::<ClientMessage>().unwrap(),
            Some(ClientMessage::ArtifactList {
                project: Some(ProjectId(7)),
                run: Some(RunId(8)),
                include_superseded: true,
            })
        ));

        let control: ControlRequest = serde_json::from_str(
            r#"{"version":1,"id":5,"workspace":"work","method":"artifact_list","params":{"project":7,"run":8,"include_superseded":false}}"#,
        )
        .unwrap();
        assert_eq!(
            control.command,
            ControlCommand::ArtifactList {
                project: Some(ProjectId(7)),
                run: Some(RunId(8)),
                include_superseded: false,
            }
        );
    }

    #[test]
    fn child_run_fork_round_trips_on_binary_and_control_protocols() {
        let fork = RunForkRequest {
            parent: RunId(8),
            name: "alternative".into(),
            path: "/work/alternative".into(),
            base: Some("main".into()),
        };
        let bytes = encode_frame(&ClientMessage::RunFork { fork: fork.clone() });
        let mut decoder = FrameDecoder::new();
        decoder.push(&bytes);
        assert!(matches!(
            decoder.decode::<ClientMessage>().unwrap(),
            Some(ClientMessage::RunFork { fork: decoded }) if decoded == fork
        ));

        let control: ControlRequest = serde_json::from_str(
            r#"{"version":1,"id":9,"workspace":"work","method":"run_fork","params":{"fork":{"parent":8,"name":"alternative","path":"/work/alternative","base":"main"}}}"#,
        )
        .unwrap();
        assert_eq!(control.command, ControlCommand::RunFork { fork });
    }

    #[test]
    fn broader_control_resources_keep_human_writable_json_shapes() {
        let task: ControlRequest = serde_json::from_str(
            r#"{"version":1,"id":10,"workspace":"work","method":"task_set_status","params":{"id":4,"status":"Doing"}}"#,
        )
        .unwrap();
        assert_eq!(
            task.command,
            ControlCommand::TaskSetStatus {
                id: 4,
                status: uniterm_core::TaskStatus::Doing,
            }
        );

        let tab: ControlRequest = serde_json::from_str(
            r#"{"version":1,"id":11,"workspace":"work","method":"tab_move","params":{"project":2,"tab":3,"direction":"Next"}}"#,
        )
        .unwrap();
        assert_eq!(
            tab.command,
            ControlCommand::TabMove {
                project: ProjectId(2),
                tab: 3,
                direction: TabMoveDirection::Next,
            }
        );
    }

    #[test]
    fn orchestration_launch_has_one_human_writable_control_shape() {
        let request = ControlRequest {
            version: CONTROL_API_VERSION,
            id: 4,
            workspace: "work".into(),
            command: ControlCommand::OrchestrationStart {
                launch: OrchestrationLaunch {
                    kind: OrchestrationKind::Workflow,
                    template: Some("pair".into()),
                    goal: "ship it".into(),
                    provider: Some("claude".into()),
                    role_providers: vec![RoleProviderSelection {
                        role: "verifier".into(),
                        provider: "codex".into(),
                    }],
                    project: None,
                },
            },
        };
        let json = serde_json::to_value(request).unwrap();
        assert_eq!(json["method"], "orchestration_start");
        assert_eq!(json["params"]["launch"]["kind"], "workflow");
        assert_eq!(json["params"]["launch"]["provider"], "claude");
        assert_eq!(
            json["params"]["launch"]["role_providers"][0]["role"],
            "verifier"
        );
        assert_eq!(
            json["params"]["launch"]["role_providers"][0]["provider"],
            "codex"
        );
        assert_eq!(
            serde_json::from_str::<OrchestrationKind>("\"Workflow\"").unwrap(),
            OrchestrationKind::Workflow
        );
    }

    #[test]
    fn established_wire_variants_keep_their_discriminants() {
        assert_eq!(wire_variant(&Command::Split(SplitAxis::LeftRight)), 0);
        assert_eq!(wire_variant(&Command::Today), 17);
        assert_eq!(
            wire_variant(&ClientMessage::Mouse {
                x: 1,
                y: 1,
                kind: MouseKind::Click,
            }),
            39
        );
        assert_eq!(wire_variant(&ClientMessage::PaneList), 40);
        assert_eq!(
            wire_variant(&ClientMessage::PaneFocus { pane: PaneId(1) }),
            41
        );
        assert_eq!(
            wire_variant(&ClientMessage::HierarchyFocus {
                project: ProjectId(1),
                tab: 1,
                pane: Some(1),
            }),
            42
        );

        assert_eq!(
            wire_variant(&ServerMessage::OpenMenu {
                menu: ChromeMenu::Tabs,
                x: 1,
                y: 1,
                width: 1,
                open_up: false,
            }),
            16
        );
        assert_eq!(
            wire_variant(&ServerMessage::OpenChromeAction {
                action: ChromeAction::NewTask,
            }),
            17
        );
        assert_eq!(
            wire_variant(&ServerMessage::Panes {
                workspace: String::new(),
                panes: Vec::new(),
            }),
            18
        );
        assert_eq!(
            wire_variant(&ServerMessage::PaneFocused {
                pane: PaneId(1),
                found: true,
            }),
            19
        );
        assert_eq!(
            wire_variant(&ServerMessage::HierarchyFocused {
                project: ProjectId(1),
                tab: 1,
                pane: Some(1),
                focused: Some(PaneId(1)),
            }),
            20
        );
    }

    #[test]
    fn handles_split_reads() {
        // A frame arriving in two chunks must still decode.
        let bytes = encode_frame(&ClientMessage::Resize { cols: 80, rows: 24 });
        let (a, b) = bytes.split_at(3);
        let mut dec = FrameDecoder::new();
        dec.push(a);
        assert!(matches!(dec.decode::<ClientMessage>(), Ok(None)));
        dec.push(b);
        assert!(matches!(
            dec.decode::<ClientMessage>().unwrap().unwrap(),
            ClientMessage::Resize { cols: 80, rows: 24 }
        ));
    }

    #[test]
    fn handles_multiple_frames_in_one_push() {
        let mut buf = encode_frame(&ClientMessage::Detach);
        buf.extend(encode_frame(&ClientMessage::Input(b"x".to_vec())));
        let mut dec = FrameDecoder::new();
        dec.push(&buf);
        assert!(matches!(
            dec.decode::<ClientMessage>().unwrap().unwrap(),
            ClientMessage::Detach
        ));
        assert!(matches!(
            dec.decode::<ClientMessage>().unwrap().unwrap(),
            ClientMessage::Input(_)
        ));
        assert!(matches!(dec.decode::<ClientMessage>(), Ok(None)));
    }

    #[test]
    fn rejects_oversized_frame() {
        let mut dec = FrameDecoder::new();
        dec.push(&u32::to_be_bytes(MAX_SERVER_FRAME + 1));
        assert!(matches!(
            dec.decode::<ClientMessage>(),
            Err(FrameError::Oversized(_))
        ));
    }

    #[test]
    fn rejects_buffer_growth_before_appending_past_the_limit() {
        let mut dec = FrameDecoder::with_max_frame(8);
        dec.push(&8u32.to_be_bytes());
        dec.push(&[0; 9]);
        assert!(dec.buf.len() <= 4);
        assert!(matches!(
            dec.decode::<ClientMessage>(),
            Err(FrameError::BufferOverflow(13))
        ));
    }

    #[test]
    fn doctor_reads_older_resource_reports_without_pending_storage() {
        let report = serde_json::json!({"type": "doctor", "data": {
            "soft_limit": 96, "hard_limit": 96, "pending_panes": 0, "durability_error": null
        }});
        assert!(matches!(
            serde_json::from_value(report),
            Ok(ControlResult::Doctor {
                storage_repair_pending: false,
                ..
            })
        ));
    }

    #[test]
    fn workspace_names_are_path_safe_and_bounded() {
        for valid in ["default", "work.api-2", "_scratch"] {
            assert_eq!(validate_workspace_name(valid), Ok(()));
        }
        for invalid in ["", ".", "..", "../work", "a/b", "two words", " trailing"] {
            assert!(validate_workspace_name(invalid).is_err(), "{invalid}");
        }
        assert_eq!(
            validate_workspace_name(&"x".repeat(MAX_WORKSPACE_NAME_BYTES + 1)),
            Err(WorkspaceNameError::TooLong)
        );
    }

    #[test]
    fn agent_evidence_authority_matches_reconciliation_order() {
        assert!(DetectionAuthority::Grid > DetectionAuthority::Process);
        assert!(DetectionAuthority::Log > DetectionAuthority::Grid);
        assert!(DetectionAuthority::Osc777 > DetectionAuthority::Log);
        assert!(DetectionAuthority::KernelExit > DetectionAuthority::Osc777);
    }

    #[test]
    fn workspace_catalog_keys_are_path_safe_and_reversible() {
        for name in ["default", "Client Work", "../../outside", "café"] {
            let key = workspace_catalog_key(name);
            assert!(key.chars().all(|character| character.is_ascii_hexdigit()));
            assert_eq!(workspace_name_from_catalog_key(&key).as_deref(), Some(name));
        }
        assert_eq!(workspace_name_from_catalog_key("../bad"), None);
    }

    #[test]
    fn workspace_layout_rejects_invalid_ratios_and_excessive_panes() {
        let invalid_ratio = WorkspaceLayoutDefinition::Split {
            dir: SplitDir::Horizontal,
            first_ratio: 0,
            first: Box::new(WorkspaceLayoutDefinition::Pane),
            second: Box::new(WorkspaceLayoutDefinition::Pane),
        };
        assert!(!invalid_ratio.is_valid());

        let mut excessive = WorkspaceLayoutDefinition::Pane;
        for _ in 1..=WorkspaceLayoutDefinition::MAX_PANES {
            excessive = WorkspaceLayoutDefinition::Split {
                dir: SplitDir::Vertical,
                first_ratio: 5_000,
                first: Box::new(WorkspaceLayoutDefinition::Pane),
                second: Box::new(excessive),
            };
        }
        assert!(!excessive.is_valid());
    }
}

/// One bounded, explicitly requested global instruction/configuration preview.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentConfigFile {
    pub label: String,
    pub path: String,
    pub exists: bool,
    pub preview: String,
    pub truncated: bool,
    pub error: Option<String>,
}

/// A live process proof, checked against both the socket peer and the Pane owner.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboxIdentity {
    /// Optional invocation grant for detached tool backends. Never logged.
    #[serde(default)]
    pub capability: Option<String>,
    /// Prevent a grant from following a Pane moved to another Project.
    #[serde(default)]
    pub capability_project: Option<ProjectId>,
    pub pane: PaneId,
    pub invocation: u64,
    pub foreground_pid: i32,
}
