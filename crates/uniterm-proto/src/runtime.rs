//! Messages across the core loop and agent runtime boundary.

use crate::{
    checkpoint, AgentConfigFile, ArtifactClaim, ArtifactId, ArtifactObservation,
    ArtifactWatchProject, ControlRequest, ControlResponse, DetectedDevServer, DetectionAuthority,
    DetectionProvenance, FileEntry, FileOperation, GitChangeStats, HandoffControlState, InboxDelta,
    InboxPageStatus, InboxPost, InboxReadCursor, OrchestrationKind, PaneId, ProjectId,
    ProviderDiskState, ProviderResolution, RunId, TimelineRequester, TimelineResumeData,
    UpgradeCandidate, WorkspaceInfo, WorktreeResult, WorktreeRuntimeOperation,
};
use serde::Serialize;
use uniterm_core::AgentStatus;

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
