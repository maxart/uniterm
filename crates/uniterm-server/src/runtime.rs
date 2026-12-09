//! Event-driven runtime services behind the typed mio boundary (Decision R1).
//!
//! The hot path is a single-threaded `mio` loop. The agentic half is a `tokio`
//! runtime on its own thread. They communicate *only* over channels, and the
//! agent side wakes the core loop with a [`mio::Waker`] - so the core loop can
//! block indefinitely with no timeout when idle (zero idle wakeups) and still
//! be woken the instant the agent runtime has something to say.
//!
//! Service-owned state stays in focused modules: ordered durability in
//! `persistence`, transport pressure in `outbox`, and domain workers below.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{bounded, select, Receiver, Sender};

mod files;
mod omarchy;
mod project_clone;
mod project_directory;
mod today_queries;
use files::{
    list_project_directory, mutate_project_file, observe_artifact, operation_parent,
    set_artifact_watches, set_project_watches, validate_artifacts, ArtifactProjectWatcher,
    ProjectWatcher,
};

pub(crate) mod inbox;
mod outbox;
mod persistence;
use mio::{Events, Poll, Token, Waker};
#[cfg(test)]
pub(crate) use persistence::hold_rename;
use uniterm_core::AgentStatus;
use uniterm_proto::{
    AgentToCore, ControlCommand, ControlEvent, ControlFrame, ControlResult, ControlStreamError,
    CoreToAgent, PaneId, ProjectId, WorkspaceInfo,
};

/// Token identifying the waker in the mio event set. Real PTY/socket fds get
/// their own tokens starting above this.
const WAKER_TOKEN: Token = Token(0);

/// Bound filesystem probes independently of requester lifetime. A cancelled
/// request still owns its slot until the blocking filesystem call completes.
static PROVIDER_RESOLUTION_SLOTS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(32)));

/// Reject excess provider work before spawning a task or queuing a disk probe.
pub(crate) fn try_provider_resolution_permit() -> Option<tokio::sync::OwnedSemaphorePermit> {
    try_resolution_slot(&PROVIDER_RESOLUTION_SLOTS)
}

fn try_resolution_slot(
    slots: &Arc<tokio::sync::Semaphore>,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    slots.clone().try_acquire_owned().ok()
}

#[cfg(test)]
struct ProviderTestGate {
    started: Sender<()>,
    release: Receiver<()>,
}

#[cfg(test)]
static PROVIDER_TEST_GATES: std::sync::LazyLock<
    std::sync::Mutex<HashMap<String, ProviderTestGate>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Deterministically model a stalled filesystem without a product-visible hook.
#[cfg(test)]
pub(crate) fn provider_resolution_gate(path: String) -> (Receiver<()>, Sender<()>) {
    let (started_tx, started_rx) = bounded(1);
    let (release_tx, release_rx) = bounded(1);
    PROVIDER_TEST_GATES.lock().unwrap().insert(
        path,
        ProviderTestGate {
            started: started_tx,
            release: release_rx,
        },
    );
    (started_rx, release_tx)
}

#[cfg(test)]
fn wait_for_provider_gate(paths: &[String]) {
    let gate = paths
        .first()
        .and_then(|path| PROVIDER_TEST_GATES.lock().unwrap().remove(path));
    if let Some(gate) = gate {
        let _ = gate.started.send(());
        let _ = gate
            .release
            .recv_timeout(std::time::Duration::from_secs(10));
    }
}

enum RuntimeInput {
    InboxDeadline,
    Core(CoreToAgent),
    Control(crate::control_api::Inbound),
    Subscription(SubscriptionEnd),
    ProviderChanged,
    ProviderLoaded(crate::providers::Catalog),
}

// An Inbox watch is a one-shot RPC. Its caller closes after reading the
// retry response. Continue admission from that disconnect, without polling.
struct WatchHandoff {
    transaction: u64,
    workspace: String,
    through: Option<u64>,
    connections: HashSet<u64>,
}

struct ActiveSubscription {
    token: u64,
    live: tokio::sync::mpsc::Sender<crate::eventlog::EventEnvelope>,
}

#[derive(Clone, Copy)]
enum SubscriptionEndAction {
    KeepConnection,
    Disconnect,
}

struct SubscriptionEnd {
    generation: u64,
    connection: u64,
    token: u64,
    action: SubscriptionEndAction,
}

struct SubscriptionStart {
    workspace: String,
    subscription: u64,
    after: u64,
    through: u64,
    output: tokio::sync::mpsc::Sender<Vec<u8>>,
    live: tokio::sync::mpsc::Receiver<crate::eventlog::EventEnvelope>,
    generation: u64,
    token: u64,
    ended: Sender<SubscriptionEnd>,
    metadata_only: bool,
}

fn control_path_workspace(path: Option<&Path>) -> Option<String> {
    path?
        .file_name()?
        .to_str()?
        .strip_suffix(".control.sock")
        .map(str::to_string)
}

/// Read the durable host catalog and probe sibling listeners only after the
/// Manage Workspaces surface explicitly asks. This runs inside
/// `spawn_blocking`, so filesystem and socket work never enters the mio loop.
fn workspace_catalog_snapshot() -> Vec<WorkspaceInfo> {
    crate::workspace_catalog::list()
        .into_iter()
        .map(|(name, definition)| {
            let running =
                std::os::unix::net::UnixStream::connect(crate::server::default_socket_path(&name))
                    .is_ok();
            WorkspaceInfo {
                name,
                windows: u32::try_from(definition.tab_count()).unwrap_or(u32::MAX),
                panes: 0,
                projects: u32::try_from(definition.projects.len()).unwrap_or(u32::MAX),
                running,
            }
        })
        .collect()
}

fn envelope_frame(
    subscription: u64,
    envelope: crate::eventlog::EventEnvelope,
    metadata_only: bool,
) -> std::io::Result<ControlFrame> {
    let event = if metadata_only {
        use crate::eventlog::LogEvent;
        match &envelope.event {
            LogEvent::AgentBound { .. } | LogEvent::AgentStatus { .. }
            | LogEvent::AgentUnbound { .. } | LogEvent::ProjectSelected { .. }
            | LogEvent::TimelineBoundary { .. }
            | LogEvent::AgentDelegated { .. } => serde_json::to_value(&envelope.event),
            LogEvent::AgentSessionLinked { pane, provider, session_id, parent_session_id, .. } => Ok(serde_json::json!({
                "AgentSessionLinked": { "pane": pane, "provider": provider, "session_id": session_id, "parent_session_id": parent_session_id }
            })),
            LogEvent::AgentSessionObserved { pane, provider, session_id, .. } => Ok(serde_json::json!({
                "AgentSessionObserved": { "pane": pane, "provider": provider, "session_id": session_id }
            })),
            LogEvent::AgentDetail { pane, invocation, detail } => {
                let (kind, loop_state) = match detail {
                    uniterm_core::AgentDetail::Summary { .. } => ("summary", None),
                    uniterm_core::AgentDetail::Notification { .. } => ("notification", None),
                    uniterm_core::AgentDetail::PermissionAsked { .. } => ("permission_asked", None),
                    uniterm_core::AgentDetail::Loop { state, .. } => ("loop", Some(state.label())),
                };
                Ok(serde_json::json!({
                    "AgentDetail": {
                        "pane": pane, "invocation": invocation,
                        "kind": kind, "loop_state": loop_state
                    }
                }))
            }
            _ => Ok(serde_json::json!({"redacted": true})),
        }
    } else { serde_json::to_value(&envelope.event) }
    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    Ok(ControlFrame::Event(ControlEvent {
        version: uniterm_proto::CONTROL_API_VERSION,
        subscription,
        sequence: envelope.sequence,
        timestamp_ms: envelope.timestamp_ms,
        workspace: envelope.workspace,
        event,
    }))
}

/// Strip provider-authored text and paths from a detail record while keeping
/// its shape, so a read-only reader learns that a notification or permission
/// exists without reading it.
fn redact_details(details: &mut uniterm_core::AgentDetails) {
    details.transcript_path = None;
    details.summary = None;
    if let Some(notification) = details.last_notification.as_mut() {
        notification.message.clear();
    }
    if let Some(permission) = details.pending_permission.as_mut() {
        permission.preview.clear();
    }
}

/// Redact at delivery, including old indexed rows and active-agent carryovers.
/// Work labels have no public provenance: observed Task titles may be prompts.
fn redact_timeline(day: &mut uniterm_core::timeline::TimelineDay) {
    use uniterm_core::timeline::TimelineKind;
    let public = |entry: &uniterm_core::timeline::TimelineEntry| {
        !matches!(entry.kind, TimelineKind::Note | TimelineKind::Prompt)
    };
    let mut index = 0;
    day.times.retain(|_| {
        let keep = day.entries.get(index).is_some_and(public);
        index += 1;
        keep
    });
    day.entries.retain(public);
    day.active_agents.retain(public);
    for entry in day.entries.iter_mut().chain(&mut day.active_agents) {
        entry.work_summary = None;
    }
}

fn subscription_error(subscription: u64, error: &std::io::Error) -> ControlFrame {
    ControlFrame::StreamError(ControlStreamError {
        version: uniterm_proto::CONTROL_API_VERSION,
        subscription,
        code: match error.kind() {
            std::io::ErrorKind::InvalidData | std::io::ErrorKind::UnexpectedEof => {
                "invalid_event_stream"
            }
            _ => "event_stream_unavailable",
        }
        .into(),
        message: error.to_string(),
    })
}

async fn stream_subscription(start: SubscriptionStart) {
    let SubscriptionStart {
        workspace,
        subscription,
        after,
        through,
        output,
        mut live,
        generation,
        token,
        ended,
        metadata_only,
    } = start;
    let report = |action| {
        let _ = ended.try_send(SubscriptionEnd {
            generation,
            connection: subscription,
            token,
            action,
        });
    };
    const HISTORY_QUEUE: usize = 8;
    let (history_tx, mut history_rx) = tokio::sync::mpsc::channel(HISTORY_QUEUE);
    let catch_up = tokio::task::spawn_blocking(move || {
        crate::eventlog::visit_through(&workspace, after, through, |envelope| {
            history_tx.blocking_send(envelope).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "subscription catch-up receiver closed",
                )
            })
        })
    });

    while let Some(envelope) = history_rx.recv().await {
        let Ok(frame) = envelope_frame(subscription, envelope, metadata_only) else {
            report(SubscriptionEndAction::Disconnect);
            return;
        };
        if !crate::control_api::send_bounded(&output, frame) {
            report(SubscriptionEndAction::Disconnect);
            return;
        }
    }
    let catch_up = match catch_up.await {
        Ok(result) => result,
        Err(error) => Err(std::io::Error::other(format!(
            "event catch-up worker failed: {error}"
        ))),
    };
    if let Err(error) = catch_up {
        let sent =
            crate::control_api::send_bounded(&output, subscription_error(subscription, &error));
        report(if sent {
            SubscriptionEndAction::KeepConnection
        } else {
            SubscriptionEndAction::Disconnect
        });
        return;
    }

    let mut cursor = through;
    while let Some(envelope) = live.recv().await {
        if envelope.sequence <= cursor {
            continue;
        }
        if envelope.sequence != cursor.saturating_add(1) {
            let error = std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "live event sequence is not contiguous",
            );
            let sent =
                crate::control_api::send_bounded(&output, subscription_error(subscription, &error));
            report(if sent {
                SubscriptionEndAction::KeepConnection
            } else {
                SubscriptionEndAction::Disconnect
            });
            return;
        }
        cursor = envelope.sequence;
        let Ok(frame) = envelope_frame(subscription, envelope, metadata_only) else {
            report(SubscriptionEndAction::Disconnect);
            return;
        };
        if !crate::control_api::send_bounded(&output, frame) {
            report(SubscriptionEndAction::Disconnect);
            return;
        }
    }
}

/// Handles the core loop keeps to talk to the agent runtime.
pub struct AgentRuntime {
    activation: Option<tokio::sync::watch::Sender<bool>>,
    to_agent: Sender<CoreToAgent>,
    preview: tokio::sync::mpsc::Sender<uniterm_proto::TimelinePreviewRequest>,
    from_agent: Receiver<AgentToCore>,
    outbox: std::cell::RefCell<outbox::Outbox>,
    thread: Option<std::thread::JoinHandle<()>>,
    shutdown_ownership: Option<Sender<Box<dyn std::any::Any + Send>>>,
}

impl AgentRuntime {
    pub(crate) fn awaiting_handoff(&self) -> bool {
        self.activation.is_some()
    }

    pub(crate) fn activate_prepared_runtime(&mut self) {
        if let Some(activate) = self.activation.take() {
            activate.send_replace(true);
        }
    }

    /// Replace the worker with a deterministic request sink for core-loop tests.
    #[cfg(test)]
    pub(crate) fn capture_requests(&mut self) -> Receiver<CoreToAgent> {
        self.shutdown();
        let (sender, receiver) = bounded(4096);
        self.to_agent = sender;
        receiver
    }

    /// Send a message to the agent runtime (called from the hot path; cheap and
    /// non-blocking).
    pub fn send(&self, msg: CoreToAgent) {
        let mut outbox = self.outbox.borrow_mut();
        outbox.push(msg);
        outbox.flush(&self.to_agent);
    }

    /// Schedule provisional evidence without waiting behind a Workspace compaction.
    pub(crate) fn preview_today(&self, request: uniterm_proto::TimelinePreviewRequest) {
        let _ = self.preview.try_send(request);
    }

    /// Reserve two FIFO entries for the authoritative projection and capture.
    pub(crate) fn checkpoint_capacity(&self) -> bool {
        self.outbox.borrow().checkpoint_capacity()
    }

    pub(crate) fn send_checkpoint(
        &self,
        name: &str,
        snapshot: uniterm_proto::checkpoint::Snapshot<uniterm_core::GridCapture>,
    ) -> bool {
        self.send(CoreToAgent::SnapshotSave {
            name: name.to_owned(),
            snapshot: Box::new(snapshot),
        });
        self.check_health().is_ok()
    }

    /// The last clean-stop capture keeps unavailable launch profiles. Shutdown
    /// may wait for the writer, including while it is returning earlier replies.
    pub(crate) fn send_final_checkpoint(
        &self,
        name: &str,
        snapshot: uniterm_proto::checkpoint::Snapshot<uniterm_core::GridCapture>,
    ) {
        let mut outbox = self.outbox.borrow_mut();
        outbox.finish_checkpoint(
            &self.to_agent,
            &self.from_agent,
            CoreToAgent::SnapshotSave {
                name: name.to_owned(),
                snapshot: Box::new(snapshot),
            },
            std::time::Instant::now() + RUNTIME_SHUTDOWN_BOUND,
        );
    }

    pub(crate) fn backlog_diagnostic(&self) -> (Option<&'static str>, usize, usize) {
        self.outbox.borrow().diagnostic()
    }

    pub(crate) fn backpressured(&self) -> bool {
        self.outbox.borrow().backpressured()
    }

    pub(crate) fn check_health(&self) -> std::io::Result<()> {
        self.outbox.borrow().check_health()
    }

    pub(crate) fn handoff_replies_pending(&self) -> bool {
        !self.from_agent.is_empty()
    }

    pub(crate) fn dispatch_sequence(&self) -> u64 {
        self.outbox.borrow().sequence
    }

    /// Take every queued reply (called by the core loop on a waker event).
    pub(crate) fn drain(&self) -> Vec<AgentToCore> {
        let mut out = Vec::new();
        while out.len() < RUNTIME_REPLY_CAPACITY {
            let Ok(m) = self.from_agent.try_recv() else {
                break;
            };
            out.push(m);
        }
        self.outbox.borrow_mut().flush(&self.to_agent);
        out
    }

    /// Flush queued runtime work and join its thread before server discovery
    /// state is removed. A timed-out worker keeps its Workspace ownership
    /// through `shutdown_retaining` until its actual exit.
    pub(crate) fn shutdown(&mut self) {
        self.shutdown_with_bound(RUNTIME_SHUTDOWN_BOUND);
    }

    /// Transfer owned lifecycle guards to the existing join thread if a
    /// durability worker outlives the normal shutdown deadline. No core state
    /// is shared; ownership is released only after the runtime actually exits.
    pub(crate) fn shutdown_retaining(&mut self, ownership: impl std::any::Any + Send) {
        self.shutdown();
        if let Some(queue) = &self.shutdown_ownership {
            let _ = queue.send(Box::new(ownership));
        }
    }

    pub(crate) fn shutdown_with_bound(&mut self, bound: Duration) {
        self.activation.take();
        let Some(handle) = self.thread.take() else {
            return;
        };
        // Keep consuming replies while flushing the bounded request backlog:
        // otherwise a full reply channel would deadlock shutdown's writer.
        let deadline = std::time::Instant::now() + bound;
        self.outbox
            .borrow_mut()
            .flush_before_shutdown(&self.to_agent, &self.from_agent, deadline);
        let (dead_tx, _dead_rx) = bounded(1);
        let old = std::mem::replace(&mut self.to_agent, dead_tx);
        drop(old);
        // Wait for the runtime thread, but never forever. A filesystem
        // watcher or a blocking task that will not wind down must not keep a
        // stopping UI alive. A timed-out durability worker can still be running;
        // shutdown_retaining transfers its Workspace claims to the join thread
        // so the disappearance of the socket cannot permit conflicting writes.
        let (done_tx, done_rx) = crossbeam_channel::bounded::<()>(1);
        let (ownership_tx, ownership_rx) =
            crossbeam_channel::unbounded::<Box<dyn std::any::Any + Send>>();
        self.shutdown_ownership = Some(ownership_tx);
        std::thread::spawn(move || {
            let _ = handle.join();
            // The receiver itself owns queued guards; even a timeout/drop of
            // AgentRuntime cannot release them before this join has finished.
            drop(ownership_rx);
            let _ = done_tx.send(());
        });
        let completed = loop {
            select! {
                recv(done_rx) -> _ => break true,
                recv(self.from_agent) -> result => {
                    if result.is_err() {
                        break done_rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).is_ok();
                    }
                },
                default(deadline.saturating_duration_since(std::time::Instant::now())) => break false,
            }
        };
        if !completed {
            eprintln!(
                "uniterm: the agent runtime did not stop within {} s; exiting anyway",
                bound.as_secs()
            );
        }
    }
}

impl Drop for AgentRuntime {
    fn drop(&mut self) {
        // Dropping the sender closes the channel; the agent thread's recv loop
        // ends and the runtime shuts down. Join so shutdown is orderly.
        // (Replace the sender with a dropped one by taking the thread handle.)
        self.shutdown();
    }
}

/// Longest a stopping server waits for its runtime thread to finish.
const RUNTIME_SHUTDOWN_BOUND: Duration = Duration::from_secs(10);

/// Longest the runtime waits for in-flight blocking tasks once its main loop
/// has returned. Dropping a tokio runtime otherwise blocks until every
/// `spawn_blocking` task ends, and a wedged one would pin the process.
const BLOCKING_DRAIN_BOUND: Duration = Duration::from_secs(3);
const RUNTIME_REPLY_CAPACITY: usize = 128;

/// Spawn the tokio agent runtime on its own thread and return handles plus the
/// waker the core loop must register in its `mio::Poll`.
pub(crate) fn spawn_agent_runtime(waker: Arc<Waker>) -> AgentRuntime {
    spawn_agent_runtime_inner(waker, None, None, None)
}

pub(crate) fn prepare_handoff_control(
    path: &Path,
    state: &uniterm_proto::HandoffControlState,
) -> std::io::Result<inbox::Service> {
    let workspace = control_path_workspace(Some(path))
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    crate::control_api::check_handoff_listeners(path, &state.listeners)?;
    inbox::Service::resume(&workspace, &state.inbox, inbox::now())
}

pub(crate) fn spawn_agent_runtime_with_control(
    waker: Arc<Waker>,
    control_path: PathBuf,
    handoff: Option<uniterm_proto::HandoffControlState>,
) -> std::io::Result<AgentRuntime> {
    let (ready_tx, ready_rx) = crossbeam_channel::bounded(1);
    let mut runtime = spawn_agent_runtime_inner(waker, Some(control_path), Some(ready_tx), handoff);
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(runtime),
        Ok(Err((kind, message))) => {
            runtime.shutdown();
            Err(std::io::Error::new(kind, message))
        }
        Err(_) => {
            runtime.shutdown();
            Err(std::io::Error::other(
                "control API runtime stopped during startup",
            ))
        }
    }
}

fn spawn_agent_runtime_inner(
    waker: Arc<Waker>,
    control_path: Option<PathBuf>,
    control_ready: Option<Sender<Result<(), (std::io::ErrorKind, String)>>>,
    handoff: Option<uniterm_proto::HandoffControlState>,
) -> AgentRuntime {
    // A single transport slot lets the core coalesce queued observations
    // locally while a runtime worker is occupied. Replies backpressure only
    // runtime producers, never the mio thread.
    let (to_agent_tx, to_agent_rx) = bounded::<CoreToAgent>(1);
    let (from_agent_tx, from_agent_rx) = bounded::<AgentToCore>(RUNTIME_REPLY_CAPACITY);

    let (preview, previews) = tokio::sync::mpsc::channel(8);
    let (activation, candidate) = match handoff {
        Some(state) => {
            let (tx, rx) = tokio::sync::watch::channel(false);
            (Some(tx), Some((state, rx)))
        }
        None => (None, None),
    };
    let thread = std::thread::Builder::new()
        .name("uniterm-agent-rt".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("build tokio agent runtime");
            rt.block_on(agent_main(
                to_agent_rx,
                previews,
                from_agent_tx,
                waker,
                control_path,
                control_ready,
                candidate,
            ));
            rt.shutdown_timeout(BLOCKING_DRAIN_BOUND);
        })
        .expect("spawn agent runtime thread");

    AgentRuntime {
        activation,
        to_agent: to_agent_tx,
        preview,
        from_agent: from_agent_rx,
        outbox: std::cell::RefCell::default(),
        thread: Some(thread),
        shutdown_ownership: None,
    }
}

/// Only detached request workers hold a lease. Sequential operations finish
/// before the next dispatcher message, and event watchers have their own lifetime.
#[derive(Default)]
struct RuntimeJobs(Arc<()>);

impl RuntimeJobs {
    fn lease(&self) -> Arc<()> {
        Arc::clone(&self.0)
    }

    fn spawn(
        &self,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        // Acquire before scheduling so a handoff message cannot overtake a
        // worker which has not been polled for the first time.
        let lease = self.lease();
        tokio::spawn(async move {
            work.await;
            drop(lease);
        })
    }

    fn pending(&self) -> bool {
        Arc::strong_count(&self.0) > 1
    }
}

/// The agent runtime's main loop. Bridges the sync crossbeam receiver into async
/// via `spawn_blocking`, dispatches each message, and wakes the core loop when
/// it has a reply. Persistence remains sequential to preserve event order.
type PreparedControl = (
    uniterm_proto::HandoffControlState,
    tokio::sync::watch::Receiver<bool>,
);

async fn agent_main(
    rx: Receiver<CoreToAgent>,
    previews: tokio::sync::mpsc::Receiver<uniterm_proto::TimelinePreviewRequest>,
    tx: Sender<AgentToCore>,
    waker: Arc<Waker>,
    control_path: Option<PathBuf>,
    control_ready: Option<Sender<Result<(), (std::io::ErrorKind, String)>>>,
    handoff: Option<PreparedControl>,
) {
    let mut omarchy = omarchy::Service::default();
    let mut omarchy_discovered = false;
    let mut control_workspace = control_path_workspace(control_path.as_deref());
    let (control_tx, control_rx) =
        bounded(usize::try_from(uniterm_proto::CONTROL_MAX_QUEUED_REQUESTS).unwrap_or(64));
    let (subscription_end_tx, subscription_end_rx) =
        bounded(uniterm_proto::CONTROL_MAX_QUEUED_REQUESTS as usize);
    let mut control_generation = 1u64;
    let mut control = None;
    let mut manager_control = None;
    let mut inbox_control = None;
    let mut inbox = inbox::Service::default();
    let mut staged_rename: Option<InboxRename> = None;
    let jobs = RuntimeJobs::default();
    let mut handoff_admission = crate::control_api::HandoffAdmission::default();
    let mut inbox_connections = HashSet::new();
    let mut peer_pids = HashMap::new();
    let mut activation = None;
    let mut prepared_sessions = None;
    let mut frozen_sessions: Option<(u64, crate::providers::sessions::Frozen)> = None;
    if let Some(path) = control_path {
        let parent = path.parent().unwrap_or(Path::new("."));
        let filename = path.file_name().unwrap_or_default();
        let manager_path = parent.join("manager").join(filename);
        let inbox_path = parent.join("inbox").join(filename);
        let start = || -> std::io::Result<_> {
            use crate::control_api::Listener;
            let tx = &control_tx;
            let gen = control_generation;
            if let Some((state, gate)) = handoff {
                activation = Some(gate);
                inbox = prepare_handoff_control(&path, &state)?;
                prepared_sessions = Some(crate::providers::sessions::Prepared::resume(
                    &state.native_sessions,
                )?);
                let listeners = state.listeners;
                let inbox = Listener::adopt(inbox_path, listeners.inbox, tx.clone(), gen, false)?;
                let manager = listeners
                    .manager
                    .map(|fd| Listener::adopt(manager_path, fd, tx.clone(), gen, true))
                    .transpose()?;
                let public = Listener::adopt(path, listeners.control, tx.clone(), gen, false)?;
                Ok((inbox, manager, public))
            } else {
                let inbox = Listener::bind(inbox_path, tx.clone(), gen).map_err(|error| {
                    std::io::Error::new(error.kind(), format!("inbox endpoint: {error}"))
                })?;
                let manager = Listener::bind_scoped(manager_path, tx.clone(), gen, true).ok();
                let public = Listener::bind(path, tx.clone(), gen)?;
                Ok((inbox, manager, public))
            }
        };
        match start() {
            Ok((inbox_listener, manager, public)) => {
                // A cold start owns the Workspace's endpoints, so it may read
                // the sealed inbox store. A handoff already carries the board.
                if activation.is_none() {
                    if let Some(workspace) = control_workspace.as_deref() {
                        inbox = inbox::Service::open(workspace);
                    }
                }
                inbox_control = Some(inbox_listener);
                manager_control = manager;
                control = Some(public);
                if let Some(ready) = control_ready {
                    let _ = ready.send(Ok(()));
                }
            }
            Err(error) => {
                if let Some(ready) = control_ready {
                    let _ = ready.send(Err((error.kind(), error.to_string())));
                }
                return;
            }
        }
    }
    if let Some(mut gate) = activation {
        if gate.wait_for(|committed| *committed).await.is_err() {
            return;
        }
        for listener in [&mut control, &mut manager_control, &mut inbox_control]
            .into_iter()
            .flatten()
        {
            listener.activate();
        }
    }
    let mut control_outputs = HashMap::new();
    let mut inbox_readers = HashSet::new();
    let mut read_only_connections = HashSet::new();
    let mut subscribe_after = HashMap::new();
    let mut control_pending_requests = 0usize;
    let mut draining_watches: Option<WatchHandoff> = None;
    let mut subscriptions: HashMap<u64, ActiveSubscription> = HashMap::new();
    let mut next_subscription_token = 1u64;
    let (provider_changed_tx, provider_changed_rx) = bounded(1);
    let _provider_watcher =
        crate::providers::ManifestWatcher::start(provider_changed_tx.clone()).ok();
    let mut providers = Arc::new(crate::providers::Catalog::load());
    let (provider_loaded_tx, provider_loaded_rx) = bounded(1);
    let mut provider_reload_inflight = false;
    let mut provider_reload_again = false;
    let mut file_watchers: HashMap<ProjectId, ProjectWatcher> = HashMap::new();
    let mut artifact_watchers: HashMap<ProjectId, ArtifactProjectWatcher> = HashMap::new();
    let git_watchers = crate::git_status::GitWatchService::new(tx.clone(), waker.clone());
    let mut dev_probes: HashMap<(PaneId, u16), tokio::task::JoinHandle<()>> = HashMap::new();
    let mut dev_probe_ports: HashSet<(PaneId, u16)> = HashSet::new();
    let mut dev_watch_active = false;
    let native_sessions = match prepared_sessions {
        Some(prepared) => {
            crate::providers::sessions::Service::start_prepared(tx.clone(), waker.clone(), prepared)
        }
        None => crate::providers::sessions::Service::start(tx.clone(), waker.clone()),
    };
    let mut process_cache: HashMap<(PaneId, i32), crate::providers::Match> = HashMap::new();
    let mut persistence = persistence::Persistence::default();
    let timeline = Arc::new(std::sync::Mutex::new(crate::timeline::Index::default()));
    let mut timeline_watch = false;
    let view_queries = today_queries::ViewQueries::default();
    let preview_worker = tokio::spawn(today_queries::serve_previews(
        previews,
        timeline.clone(),
        tx.clone(),
        waker.clone(),
    ));
    let worktree_serial = Arc::new(tokio::sync::Mutex::new(()));
    loop {
        let rx2 = rx.clone();
        let control_rx2 = control_rx.clone();
        let subscription_end_rx2 = subscription_end_rx.clone();
        let provider_changed_rx2 = provider_changed_rx.clone();
        let provider_loaded_rx2 = provider_loaded_rx.clone();
        inbox.tick(&control_outputs);
        let changed = inbox.take_reader_changes();
        if !inbox_readers.is_empty()
            && !changed.is_empty()
            && tx
                .send(AgentToCore::InboxReaderChanged { projects: changed })
                .is_ok()
        {
            let _ = waker.wake();
        }
        let inbox_deadline = inbox
            .timeout()
            .map(crossbeam_channel::after)
            .unwrap_or_else(crossbeam_channel::never);
        let recv = tokio::task::spawn_blocking(move || {
            select! {
                recv(inbox_deadline) -> _ => Ok(RuntimeInput::InboxDeadline),
                recv(rx2) -> msg => msg.map(RuntimeInput::Core),
                recv(control_rx2) -> msg => msg.map(RuntimeInput::Control),
                recv(subscription_end_rx2) -> msg => msg.map(RuntimeInput::Subscription),
                recv(provider_changed_rx2) -> msg => msg.map(|()| RuntimeInput::ProviderChanged),
                recv(provider_loaded_rx2) -> msg => msg.map(RuntimeInput::ProviderLoaded),
            }
        })
        .await;
        let input = match recv {
            Ok(Ok(input)) => input,
            _ => break,
        };
        let msg = match input {
            RuntimeInput::InboxDeadline => continue,
            RuntimeInput::Core(msg) => {
                // Consuming the transport slot grants real capacity to the
                // core outbox. Wake it even when this request has no reply.
                let _ = waker.wake();
                msg
            }
            RuntimeInput::ProviderChanged => {
                if provider_reload_inflight {
                    provider_reload_again = true;
                } else {
                    provider_reload_inflight = true;
                    let loaded = provider_loaded_tx.clone();
                    tokio::task::spawn_blocking(move || {
                        let _ = loaded.try_send(crate::providers::Catalog::load());
                    });
                }
                continue;
            }
            RuntimeInput::ProviderLoaded(catalog) => {
                let activate = catalog.activation_valid();
                if activate {
                    providers = Arc::new(catalog);
                    process_cache.clear();
                }
                provider_reload_inflight = false;
                if activate {
                    if tx.send(AgentToCore::ProviderManifestsReloaded).is_err() {
                        break;
                    }
                    let _ = waker.wake();
                }
                if provider_reload_again {
                    provider_reload_again = false;
                    let _ = provider_changed_tx.try_send(());
                }
                continue;
            }
            RuntimeInput::Subscription(ended) => {
                if ended.generation != control_generation
                    || subscriptions
                        .get(&ended.connection)
                        .is_none_or(|active| active.token != ended.token)
                {
                    continue;
                }
                subscriptions.remove(&ended.connection);
                if matches!(ended.action, SubscriptionEndAction::Disconnect) {
                    control_outputs.remove(&ended.connection);
                    subscribe_after.retain(|(tracked, _), _| *tracked != ended.connection);
                }
                continue;
            }
            RuntimeInput::Control(crate::control_api::Inbound::Connected {
                generation,
                connection,
                output,
                read_only,
                inbox_only,
                peer_pid,
            }) => {
                if generation != control_generation {
                    continue;
                }
                control_outputs.insert(connection, output);
                peer_pids.insert(connection, peer_pid);
                if inbox_only {
                    inbox_connections.insert(connection);
                }
                if read_only {
                    read_only_connections.insert(connection);
                }
                continue;
            }
            RuntimeInput::Control(crate::control_api::Inbound::Request {
                generation,
                connection,
                request,
            }) => {
                let request = *request;
                if generation != control_generation || !control_outputs.contains_key(&connection) {
                    continue;
                }
                if inbox_connections.contains(&connection)
                    && !matches!(
                        request.command,
                        ControlCommand::Inbox {
                            identity: Some(_),
                            ..
                        } | ControlCommand::AgentHookContext { .. }
                    )
                {
                    if let Some(output) = control_outputs.get(&connection) {
                        crate::control_api::send_bounded(output, ControlFrame::Response(uniterm_proto::ControlResponse::error(request.id, "inbox_only", "Restricted inbox endpoint requires a live invocation and allows only inbox operations")));
                    }
                    continue;
                }
                if let ControlCommand::Inbox {
                    identity: Some(identity),
                    project,
                    operation,
                    ..
                } = &request.command
                {
                    let foreground = identity.foreground_pid;
                    let peer = peer_pids.get(&connection).copied().flatten();
                    let valid = if identity.capability.is_some()
                        && !matches!(operation, uniterm_core::inbox::Operation::Credential)
                    {
                        inbox.valid_capability(identity, *project)
                    } else {
                        tokio::task::spawn_blocking(move || {
                            peer.is_some_and(|pid| {
                                crate::hook_process::belongs_to_invocation(pid, foreground)
                            })
                        })
                        .await
                        .unwrap_or(false)
                    };
                    if !valid {
                        if let Some(output) = control_outputs.get(&connection) {
                            crate::control_api::send_bounded(
                                output,
                                ControlFrame::Response(uniterm_proto::ControlResponse::error(
                                    request.id,
                                    "stale_invocation",
                                    "Socket peer is not a descendant of this invocation",
                                )),
                            );
                        }
                        continue;
                    }
                }
                if read_only_connections.contains(&connection)
                    && !matches!(
                        request.command,
                        ControlCommand::TimelineQuery { .. }
                            | ControlCommand::OverwatchPrune {
                                expected_sequence: None,
                                confirmed: false,
                                ..
                            }
                            | ControlCommand::OverwatchContext
                            | ControlCommand::OverwatchContextPage { .. }
                            | ControlCommand::Overwatch {
                                operation: uniterm_core::overwatch::Operation::Status
                            }
                            | ControlCommand::AgentList
                            | ControlCommand::Capabilities
                            | ControlCommand::Subscribe { .. }
                    )
                {
                    if let Some(output) = control_outputs.get(&connection) {
                        let response = uniterm_proto::ControlResponse::error(request.id, "read_only", "The manager endpoint permits only timeline, fleet, and metadata subscriptions");
                        crate::control_api::send_bounded(output, ControlFrame::Response(response));
                    }
                    continue;
                }
                if let ControlCommand::InboxPeer {
                    project,
                    author,
                    proof,
                    operation,
                    ..
                } = &request.command
                {
                    if let Some(error) =
                        inbox.peer_error(request.id, *project, author, Some(proof), operation)
                    {
                        if let Some(output) = control_outputs.get(&connection) {
                            crate::control_api::send_bounded(output, ControlFrame::Response(error));
                        }
                        continue;
                    }
                }
                let pending_limit =
                    usize::try_from(uniterm_proto::CONTROL_MAX_QUEUED_REQUESTS).unwrap_or(64);
                if let ControlCommand::AgentHookReport {
                    source_pid,
                    foreground_pid,
                    ..
                } = &request.command
                {
                    let (source, foreground) = (*source_pid, *foreground_pid);
                    let valid = tokio::task::spawn_blocking(move || {
                        crate::hook_process::belongs_to_invocation(source, foreground)
                    })
                    .await
                    .unwrap_or(false);
                    if !valid {
                        if let Some(output) = control_outputs.get(&connection) {
                            let response = uniterm_proto::ControlResponse::error(
                                request.id,
                                "stale_invocation",
                                "Hook process does not belong to the current Pane invocation",
                            );
                            crate::control_api::send_bounded(
                                output,
                                ControlFrame::Response(response),
                            );
                        }
                        continue;
                    }
                }
                if control_pending_requests >= pending_limit {
                    if let Some(output) = control_outputs.get(&connection) {
                        crate::control_api::send_bounded(
                            output,
                            ControlFrame::Response(uniterm_proto::ControlResponse::error(
                                request.id,
                                "server_busy",
                                "Request was not accepted; retry after pending requests complete",
                            )),
                        );
                    }
                    continue;
                }
                if let ControlCommand::Subscribe { after_sequence } = &request.command {
                    subscribe_after.insert((connection, request.id), *after_sequence);
                }
                if tx
                    .send(AgentToCore::ControlRequest {
                        connection,
                        request,
                    })
                    .is_err()
                {
                    break;
                }
                control_pending_requests = control_pending_requests.saturating_add(1);
                let _ = waker.wake();
                continue;
            }
            RuntimeInput::Control(crate::control_api::Inbound::Disconnected {
                generation,
                connection,
            }) => {
                if generation != control_generation {
                    continue;
                }
                control_outputs.remove(&connection);
                read_only_connections.remove(&connection);
                inbox_connections.remove(&connection);
                peer_pids.remove(&connection);
                inbox.disconnect(connection);
                subscribe_after.retain(|(tracked, _), _| *tracked != connection);
                subscriptions.remove(&connection);
                if tx
                    .send(AgentToCore::ControlDisconnected { connection })
                    .is_ok()
                {
                    let _ = waker.wake();
                }
                if let Some(pending) = &mut draining_watches {
                    pending.connections.remove(&connection);
                }
                let Some(pending) = draining_watches.take_if(|p| p.connections.is_empty()) else {
                    continue;
                };
                CoreToAgent::HandoffControlAdmission {
                    transaction: pending.transaction,
                    workspace: pending.workspace,
                    through: pending.through,
                    pause: true,
                }
            }
        };

        dev_probes.retain(|_, task| !task.is_finished());

        if let CoreToAgent::PtyExited { pane } | CoreToAgent::PaneClosed { pane } = &msg {
            inbox.forget(*pane, &control_outputs);
            native_sessions.forget(*pane);
            process_cache.retain(|(tracked, _), _| tracked != pane);
            dev_probe_ports.retain(|(tracked, _)| tracked != pane);
            dev_probes.retain(|(tracked, _), task| {
                if tracked == pane {
                    task.abort();
                    false
                } else {
                    true
                }
            });
        }

        let reply = match msg {
            CoreToAgent::InboxReaderInterest { client, open } => {
                if open {
                    inbox_readers.insert(client);
                } else {
                    inbox_readers.remove(&client);
                }
                None
            }
            CoreToAgent::ReadInbox {
                client,
                request,
                project,
                cursor,
            } => {
                let peers = request & uniterm_proto::INBOX_PEER_REQUEST != 0;
                let (posts, status, omitted) = inbox.reader_page(project, cursor, peers);
                let parents = if request & uniterm_proto::INBOX_LIVE_REQUEST != 0 {
                    inbox.reader_parents(&posts)
                } else {
                    Vec::new()
                };
                Some(AgentToCore::InboxPage {
                    client,
                    request,
                    project,
                    posts,
                    parents,
                    status,
                    notice: inbox.reader_notice(omitted),
                })
            }
            CoreToAgent::ReadInboxDelta {
                client,
                request,
                project,
                ids,
            } => {
                let peers = request & uniterm_proto::INBOX_PEER_REQUEST != 0;
                let (delta, omitted) = inbox.reader_delta(project, &ids, peers);
                Some(AgentToCore::InboxDelta {
                    client,
                    request,
                    project,
                    delta,
                    notice: inbox.reader_notice(omitted),
                })
            }
            CoreToAgent::Inbox {
                connection,
                request_id,
                project,
                author,
                peer_proof,
                epoch,
                operation,
            } => {
                control_pending_requests = control_pending_requests.saturating_sub(1);
                let Some(output) = control_outputs.get(&connection) else {
                    continue;
                };
                if matches!(author, uniterm_core::inbox::Author::Peer(_)) {
                    if let Some(error) = inbox.peer_error(
                        request_id,
                        project,
                        &author,
                        peer_proof.as_deref(),
                        &operation,
                    ) {
                        crate::control_api::send_bounded(output, ControlFrame::Response(error));
                        continue;
                    }
                }
                inbox.request(
                    connection,
                    request_id,
                    project,
                    author,
                    epoch,
                    operation,
                    &control_outputs,
                );
                None
            }
            CoreToAgent::PrepareWorkspaceRename { old, new, socket } => {
                let transfer = InboxRename { old, new, socket };
                let result = if persistence.events_failed(&transfer.old) {
                    Err("Workspace has a failed event writer".to_string())
                } else if staged_rename.is_some() {
                    Err("Workspace rename already in progress".to_string())
                } else {
                    inbox.renamed(&transfer.new).and_then(|mut next| {
                        transfer.stage().map_err(|error| error.to_string())?;
                        next.suspend_store(true);
                        inbox = next;
                        Ok(())
                    })
                };
                let reply = AgentToCore::WorkspaceRenamePrepared {
                    old: transfer.old.clone(),
                    new: transfer.new.clone(),
                    result: result.clone(),
                };
                if result.is_ok() {
                    staged_rename = Some(transfer);
                }
                Some(reply)
            }
            CoreToAgent::ControlRename { workspace, path } => {
                control_outputs.clear();
                subscribe_after.clear();
                subscriptions.clear();
                frozen_sessions.take();
                handoff_admission.renamed([
                    control.as_ref(),
                    manager_control.as_ref(),
                    inbox_control.as_ref(),
                ]);
                drop(control.take());
                drop(manager_control.take());
                drop(inbox_control.take());
                inbox_connections.clear();
                peer_pids.clear();
                read_only_connections.clear();
                control_generation = control_generation.saturating_add(1);
                inbox_control = crate::control_api::Listener::bind(
                    Path::new(&path)
                        .parent()
                        .unwrap_or(Path::new("."))
                        .join("inbox")
                        .join(Path::new(&path).file_name().unwrap_or_default()),
                    control_tx.clone(),
                    control_generation,
                )
                .ok();

                control_workspace = Some(workspace);
                let manager_path = Path::new(&path)
                    .parent()
                    .unwrap_or(Path::new("."))
                    .join("manager")
                    .join(Path::new(&path).file_name().unwrap_or_default());
                manager_control = crate::control_api::Listener::bind_scoped(
                    manager_path,
                    control_tx.clone(),
                    control_generation,
                    true,
                )
                .ok();
                control = crate::control_api::Listener::bind(
                    PathBuf::from(path),
                    control_tx.clone(),
                    control_generation,
                )
                .map_err(|error| eprintln!("uniterm: renamed control API unavailable: {error}"))
                .ok();
                None
            }
            CoreToAgent::ControlResponse {
                connection,
                mut response,
            } => {
                if read_only_connections.contains(&connection) {
                    match response.result.as_mut() {
                        Some(ControlResult::Timeline { day }) => {
                            redact_timeline(day);
                        }
                        Some(ControlResult::Fleet { entries, .. }) => {
                            for entry in entries {
                                entry.evidence.clear();
                                // Fleet names lack explicit/automatic provenance;
                                // automatic labels can be copied from a prompt.
                                entry.tab_name = format!("Tab {}", entry.tab);
                                // The manager endpoint sees that details
                                // exist, never their provider-authored text.
                                redact_details(&mut entry.details);
                            }
                        }
                        Some(ControlResult::Capabilities { capabilities, .. }) => {
                            *capabilities = vec![
                                "timeline.query".into(),
                                "agent.list".into(),
                                "manager.read_only".into(),
                                "subscribe".into(),
                            ]
                        }
                        _ => {}
                    }
                }
                control_pending_requests = control_pending_requests.saturating_sub(1);
                let pending_cursor = subscribe_after.remove(&(connection, response.id));
                let mut subscribed_through = match &response.result {
                    Some(ControlResult::Subscribed {
                        current_sequence, ..
                    }) => Some(*current_sequence),
                    _ => None,
                };
                if subscribed_through.is_some()
                    && subscriptions
                        .get(&connection)
                        .is_some_and(|subscription| !subscription.live.is_closed())
                {
                    response = uniterm_proto::ControlResponse::error(
                        response.id,
                        "already_subscribed",
                        "one control connection may own only one event subscription",
                    );
                    subscribed_through = None;
                }
                if let Some(output) = control_outputs.get(&connection).cloned() {
                    if !crate::control_api::send_bounded(&output, ControlFrame::Response(response))
                    {
                        control_outputs.remove(&connection);
                        subscriptions.remove(&connection);
                    } else if let Some(through) = subscribed_through {
                        let after = pending_cursor.unwrap_or(0);
                        if let Some(workspace) = control_workspace.clone() {
                            let capacity =
                                usize::try_from(uniterm_proto::CONTROL_MAX_QUEUED_FRAMES)
                                    .unwrap_or(64);
                            let (live, live_rx) = tokio::sync::mpsc::channel(capacity);
                            let subscription_token = next_subscription_token;
                            next_subscription_token = next_subscription_token.saturating_add(1);
                            subscriptions.insert(
                                connection,
                                ActiveSubscription {
                                    token: subscription_token,
                                    live,
                                },
                            );
                            jobs.spawn(stream_subscription(SubscriptionStart {
                                workspace,
                                subscription: connection,
                                after,
                                through,
                                output,
                                live: live_rx,
                                generation: control_generation,
                                token: subscription_token,
                                ended: subscription_end_tx.clone(),
                                metadata_only: read_only_connections.contains(&connection),
                            }));
                        }
                    }
                }
                None
            }
            CoreToAgent::CloneRepository { request, url, root } => {
                let tx = tx.clone();
                let waker = waker.clone();
                jobs.spawn(async move {
                    let result = project_clone::run(&url, root).await;
                    if tx
                        .send(AgentToCore::RepositoryCloned { request, result })
                        .is_ok()
                    {
                        let _ = waker.wake();
                    }
                });
                None
            }
            CoreToAgent::ProjectDirectoryValidate { project, root } => {
                let tx = tx.clone();
                let waker = waker.clone();
                jobs.spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        project_directory::validate(root.trim())
                    })
                    .await
                    .unwrap_or_else(|error| Err(format!("Directory validation failed: {error}")));
                    if tx
                        .send(AgentToCore::ProjectDirectoryValidated { project, result })
                        .is_ok()
                    {
                        let _ = waker.wake();
                    }
                });
                None
            }
            CoreToAgent::WorktreeRun {
                request,
                workspace,
                operation,
            } => {
                if persistence.events_failed(&workspace)
                    && !matches!(
                        &operation,
                        uniterm_proto::WorktreeRuntimeOperation::Inspect {
                            action: uniterm_proto::WorktreeAction::List,
                            ..
                        } | uniterm_proto::WorktreeRuntimeOperation::RollbackAdd { .. }
                    )
                {
                    Some(AgentToCore::WorktreeFinished {
                    request,
                    result: crate::worktree::reject(
                        operation,
                        "worktree operation refused because Workspace durability is unavailable",
                    ),
                    })
                } else {
                    let tx = tx.clone();
                    let waker = waker.clone();
                    let serial = worktree_serial.clone();
                    jobs.spawn(async move {
                        let _guard = serial.lock().await;
                        let result =
                            tokio::task::spawn_blocking(move || crate::worktree::run(operation))
                                .await
                                .expect("worktree operation");
                        if tx
                            .send(AgentToCore::WorktreeFinished { request, result })
                            .is_ok()
                        {
                            let _ = waker.wake();
                        }
                    });
                    None
                }
            }
            CoreToAgent::OscAgentEvent { pane, .. } => {
                // Real code parses the OSC 777 payload and reconciles status.
                Some(AgentToCore::SetAgentStatus {
                    pane,
                    status: AgentStatus::Working,
                })
            }
            CoreToAgent::PtyExited { pane } | CoreToAgent::PaneClosed { pane } => {
                Some(AgentToCore::SetAgentStatus {
                    pane,
                    status: AgentStatus::Exited,
                })
            }
            // Manage Agents disk work: PATH probes, connector settings reads,
            // and the toggle's settings-file edit all block on the filesystem,
            // so they run here (spawn_blocking), never on the core loop.
            CoreToAgent::OverwatchModels {
                client,
                request,
                provider,
                search_path,
                cwd,
                refresh,
            } => {
                let tx = tx.clone();
                let waker = waker.clone();
                let permit = try_provider_resolution_permit();
                jobs.spawn(async move {
                    let catalog = if let Some(_permit) = permit {
                        let requested = provider.clone();
                        let resolved = tokio::task::spawn_blocking(move || {
                            crate::workflow::resolve_agent_on_search_path(
                                Some(&requested),
                                &search_path,
                            )
                        })
                        .await
                        .ok()
                        .flatten();
                        if let Some((actual, command)) = resolved {
                            if actual == provider {
                                crate::providers::model_catalog::discover(
                                    &provider,
                                    &command,
                                    std::path::Path::new(&cwd),
                                    refresh,
                                )
                                .await
                            } else {
                                uniterm_core::agent_models::ModelCatalog { provider, notice: "The executable belongs to a different harness. Check Manage Agents.".into(), ..Default::default() }
                            }
                        } else {
                            uniterm_core::agent_models::ModelCatalog { provider, notice: "Harness executable unavailable. Install it or choose another harness.".into(), ..Default::default() }
                        }
                    } else {
                        uniterm_core::agent_models::ModelCatalog {
                            provider,
                            notice: "Model discovery is busy. Refresh to retry.".into(),
                            ..Default::default()
                        }
                    };
                    if tx
                        .send(AgentToCore::OverwatchModels {
                            client,
                            request,
                            catalog,
                        })
                        .is_ok()
                    {
                        let _ = waker.wake();
                    }
                });
                None
            }
            CoreToAgent::ResolveProviders {
                request,
                search_path,
                requested,
            } => {
                let tx = tx.clone();
                let waker = waker.clone();
                let Some(permit) = try_provider_resolution_permit() else {
                    if tx
                        .send(AgentToCore::ProvidersResolved {
                            request,
                            entries: Vec::new(),
                            error: Some("provider discovery is busy; retry shortly".into()),
                        })
                        .is_ok()
                    {
                        let _ = waker.wake();
                    }
                    continue;
                };
                jobs.spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        #[cfg(test)]
                        wait_for_provider_gate(&search_path);
                        requested
                            .into_iter()
                            .map(|requested| {
                                let resolved = crate::workflow::resolve_agent_on_search_path(
                                    requested.as_deref(),
                                    &search_path,
                                );
                                uniterm_proto::ProviderResolution {
                                    requested,
                                    resolved,
                                }
                            })
                            .collect::<Vec<_>>()
                    })
                    .await;
                    let (entries, error) = match result {
                        Ok(entries) => (entries, None),
                        Err(error) => (Vec::new(), Some(error.to_string())),
                    };
                    if tx
                        .send(AgentToCore::ProvidersResolved {
                            request,
                            entries,
                            error,
                        })
                        .is_ok()
                    {
                        let _ = waker.wake();
                    }
                });
                None
            }
            CoreToAgent::AgentsDiskQuery {
                client,
                search_path,
            } => Some(
                tokio::task::spawn_blocking(move || AgentToCore::AgentsDiskState {
                    client,
                    providers: providers_disk_state(&search_path),
                    error: None,
                })
                .await
                .expect("agents disk probe"),
            ),
            CoreToAgent::AgentConfigQuery { client } => Some(
                tokio::task::spawn_blocking(move || AgentToCore::AgentConfigFiles {
                    client,
                    items: crate::agent_config::list(),
                })
                .await
                .expect("configuration read"),
            ),
            CoreToAgent::AgentConfigEdit {
                client,
                project,
                path,
                command,
            } => Some(
                tokio::task::spawn_blocking(move || {
                    let error = validate_editor_command(&command)
                        .and_then(|()| crate::agent_config::prepare(&path).map(|_| ()))
                        .err();
                    AgentToCore::AgentConfigReady {
                        client,
                        project,
                        path,
                        command,
                        error,
                    }
                })
                .await
                .expect("configuration editor"),
            ),
            CoreToAgent::ConnectorsInstallAll {
                client,
                search_path,
            } => Some(
                tokio::task::spawn_blocking(move || {
                    let mut failures = Vec::new();
                    for provider in providers_disk_state(&search_path) {
                        if provider.installed
                            && provider.connector != uniterm_proto::ConnectorStatus::Unsupported
                        {
                            if let Err(error) = crate::connectors::install(&provider.id).0 {
                                failures.push(format!("{}: {error}", provider.id));
                            }
                        }
                    }
                    AgentToCore::AgentsDiskState {
                        client,
                        providers: providers_disk_state(&search_path),
                        error: (!failures.is_empty()).then(|| failures.join("; ")),
                    }
                })
                .await
                .expect("connector installation"),
            ),
            CoreToAgent::ConnectorToggle {
                agent,
                client,
                search_path,
            } => Some(
                tokio::task::spawn_blocking(move || {
                    let result = if crate::connectors::status(&agent)
                        == uniterm_proto::ConnectorStatus::Installed
                    {
                        crate::connectors::remove(&agent).0
                    } else {
                        crate::connectors::install(&agent).0
                    };
                    let error = result.err().map(|e| e.to_string());
                    AgentToCore::AgentsDiskState {
                        client,
                        providers: providers_disk_state(&search_path),
                        error,
                    }
                })
                .await
                .expect("connector toggle"),
            ),
            CoreToAgent::ConfigSave { client, text } => Some(
                tokio::task::spawn_blocking(move || AgentToCore::ConfigSaved {
                    client,
                    error: save_config_atomic(&text)
                        .err()
                        .map(|error| error.to_string()),
                })
                .await
                .expect("config save"),
            ),
            CoreToAgent::EditorSettingsValidate {
                client,
                editor,
                editor_rules,
            } => Some(
                tokio::task::spawn_blocking(move || {
                    let error = validate_editor_commands(&editor, &editor_rules).err();
                    AgentToCore::EditorSettingsValidated {
                        client,
                        editor,
                        editor_rules,
                        error,
                    }
                })
                .await
                .expect("editor settings validation"),
            ),
            CoreToAgent::EditorLaunchExternal {
                project,
                path,
                command,
                cwd,
            } => {
                let tx = tx.clone();
                let waker = waker.clone();
                // The editor is busy until its final reply reaches the core.
                // Move the lease into the reply so the worker cannot keep it
                // alive after the core consumes that reply and retries an update.
                let completion = jobs.lease();
                tokio::spawn(async move {
                    let error = launch_external_editor(&command, &path, &cwd).await.err();
                    if tx
                        .send(AgentToCore::EditorExternalFinished {
                            project,
                            error,
                            completion,
                        })
                        .is_ok()
                    {
                        let _ = waker.wake();
                    }
                });
                None
            }
            CoreToAgent::EditorOpen {
                project,
                path,
                command,
            } => Some(
                tokio::task::spawn_blocking(move || AgentToCore::EditorResolved {
                    project,
                    canonical_path: std::fs::canonicalize(&path)
                        .map(|path| path.to_string_lossy().into_owned())
                        .unwrap_or_else(|_| path.clone()),
                    path,
                    error: validate_editor_command(&command).err(),
                    reuse_tab: editor_reuses_tab(&command),
                    command,
                })
                .await
                .expect("file editor validation"),
            ),
            CoreToAgent::SnapshotSave { name, snapshot } => {
                persistence.save_snapshot(name, snapshot).await
            }
            CoreToAgent::SnapshotDelete { name } => persistence.delete_snapshot(name).await,
            CoreToAgent::PrepareServerUpgrade {
                workspace,
                release,
                requester,
            } => {
                let tx = tx.clone();
                let waker = waker.clone();
                // The core admits exactly one upgrade and cannot freeze until
                // this reply arrives. A job lease here would race our own reply.
                tokio::spawn(async move {
                    let candidate = tokio::task::spawn_blocking(move || {
                        crate::server::handoff::stage(&workspace, &release)
                    })
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| {
                        r.map(|candidate| candidate.map(Arc::new))
                            .map_err(|e| e.to_string())
                    });
                    if tx
                        .send(AgentToCore::ServerUpgradePrepared {
                            requester,
                            candidate,
                        })
                        .is_ok()
                    {
                        let _ = waker.wake();
                    }
                });
                None
            }
            CoreToAgent::StorageRepairFence { request } => {
                Some(AgentToCore::StorageRepairFenced { request })
            }
            CoreToAgent::VerifyEventCursor { workspace, through } => {
                Some(AgentToCore::EventCursorVerified {
                    result: persistence.verify_cursor(&workspace, through).await,
                    workspace,
                    through,
                })
            }
            CoreToAgent::RelinquishHandoffControl {
                retired,
                workspace,
                transaction,
            } => {
                let result = if control_workspace.as_deref() == Some(workspace.as_str()) {
                    handoff_admission
                        .relinquish(
                            transaction,
                            [&mut control, &mut manager_control, &mut inbox_control],
                        )
                        .map(|()| None)
                } else {
                    Err("control endpoints belong to a different Workspace".into())
                };
                if result.is_ok() {
                    if let Some((_, observer)) = frozen_sessions.take() {
                        observer.retire();
                    }
                    // EOF normally releases the replacement here, before unrelated
                    // workers drain. Closing the last source descriptor is the fallback.
                    if let Some(retired) = retired {
                        let _ = retired.shutdown(std::net::Shutdown::Write);
                    }
                }
                Some(AgentToCore::HandoffControlAdmissionChanged {
                    transaction,
                    result,
                })
            }
            CoreToAgent::HandoffControlAdmission {
                through,
                workspace,
                transaction,
                pause,
            } => {
                if !pause {
                    if draining_watches
                        .take_if(|p| p.transaction == transaction && p.workspace == workspace)
                        .is_some()
                    {
                        handoff_admission.cancel_watch_drain(transaction);
                    }
                } else if draining_watches.is_none()
                    && handoff_admission.can_prepare(transaction)
                    && control_workspace.as_deref() == Some(&workspace)
                    && !jobs.pending()
                    && !provider_reload_inflight
                    && control_pending_requests == 0
                    && subscriptions.is_empty()
                    && subscribe_after.is_empty()
                {
                    let connections = inbox.interrupt_watches_for_handoff(&control_outputs);
                    if !connections.is_empty() {
                        draining_watches = Some(WatchHandoff {
                            transaction,
                            workspace,
                            through,
                            connections,
                        });
                        continue;
                    }
                }
                let result = async {
                    if control_workspace.as_deref() != Some(workspace.as_str()) {
                        return Err("control endpoints belong to a different Workspace".into());
                    }
                    if pause && (jobs.pending() || provider_reload_inflight) {
                        return Err("Workspace has a background operation in progress".into());
                    }
                    if let Some(through) = through {
                        persistence.verify_cursor(&workspace, through).await?;
                    }
                    let snapshot = pause.then(|| inbox.checkpoint(&workspace)).transpose()?;
                    let listeners = handoff_admission
                        .change(
                            transaction,
                            pause,
                            [
                                control.as_ref(),
                                manager_control.as_ref(),
                                inbox_control.as_ref(),
                            ],
                            || {
                                !control_rx.is_empty()
                                    || !control_outputs.is_empty()
                                    || control_pending_requests != 0
                                    || !subscriptions.is_empty()
                                    || !subscribe_after.is_empty()
                            },
                        )
                        .await?;
                    let Some((listeners, inbox)) = listeners.zip(snapshot) else {
                        if frozen_sessions
                            .as_ref()
                            .is_some_and(|(owner, _)| *owner == transaction)
                        {
                            frozen_sessions.take();
                        }
                        return Ok(None);
                    };
                    if frozen_sessions.is_none() {
                        match native_sessions.freeze().await {
                            Ok(observer) => frozen_sessions = Some((transaction, observer)),
                            Err(error) => {
                                handoff_admission
                                    .change(
                                        transaction,
                                        false,
                                        [
                                            control.as_ref(),
                                            manager_control.as_ref(),
                                            inbox_control.as_ref(),
                                        ],
                                        || false,
                                    )
                                    .await?;
                                return Err(error);
                            }
                        }
                    }
                    let native_sessions = frozen_sessions
                        .as_ref()
                        .expect("prepared session observer")
                        .1
                        .bytes
                        .clone();
                    Ok(Some(uniterm_proto::HandoffControlState {
                        listeners,
                        inbox,
                        native_sessions,
                    }))
                }
                .await;
                // From an admitted pause until it is lifted, the replacement
                // may own the inbox store; this engine must not write it.
                // A refused change leaves the earlier decision in force.
                match &result {
                    Ok(Some(_)) if pause => inbox.suspend_store(true),
                    Ok(_) if !pause => inbox.suspend_store(false),
                    _ => {}
                }
                Some(AgentToCore::HandoffControlAdmissionChanged {
                    transaction,
                    result,
                })
            }
            CoreToAgent::InboxRetention(retention) => {
                inbox.set_retention(retention);
                None
            }
            CoreToAgent::EventAppend { name, line } => {
                if let Ok(event) = serde_json::from_str::<crate::eventlog::EventEnvelope>(&line) {
                    match event.event {
                        crate::eventlog::LogEvent::AgentBound { pane, .. }
                        | crate::eventlog::LogEvent::AgentResumed { pane, .. }
                        | crate::eventlog::LogEvent::AgentUnbound { pane }
                        | crate::eventlog::LogEvent::PaneClosed { pane } => {
                            inbox.forget(PaneId(pane), &control_outputs)
                        }
                        // A Pane that changed Project loses the claims, grants and
                        // watches it held in the Project it left.
                        crate::eventlog::LogEvent::TabProjectChanged { ref panes, .. } => {
                            for pane in panes {
                                inbox.forget(*pane, &control_outputs);
                            }
                        }
                        crate::eventlog::LogEvent::WorkspaceProjected { state } => inbox
                            .retain_projects(
                                &state.projects.iter().map(|p| p.id).collect(),
                                &control_outputs,
                            ),
                        _ => {}
                    }
                }
                let (reply, appended) = persistence.append_event(name, line).await;
                let changed = appended
                    .as_ref()
                    .filter(|event| timeline_watch && crate::timeline::changes_day(&event.event))
                    .map(|event| event.sequence);
                if let Some(envelope) = appended {
                    let ids: Vec<_> = subscriptions.keys().copied().collect();
                    for connection in ids {
                        let sent = subscriptions.get(&connection).is_some_and(|subscription| {
                            subscription.live.try_send(envelope.clone()).is_ok()
                        });
                        if !sent {
                            subscriptions.remove(&connection);
                            control_outputs.remove(&connection);
                        }
                    }
                }
                reply.or_else(|| changed.map(|sequence| AgentToCore::TimelineChanged { sequence }))
            }
            CoreToAgent::NativeResumeResolve {
                request,
                wait_for_slot,
                provider,
                argv,
                search_path,
            } => {
                let permit = try_provider_resolution_permit();
                if permit.is_none() && !wait_for_slot {
                    if tx
                        .send(AgentToCore::NativeResumeResolved {
                            request,
                            result: Err(
                                "Provider discovery is busy; retry the saved session".into()
                            ),
                        })
                        .is_ok()
                    {
                        let _ = waker.wake();
                    }
                    continue;
                }
                let tx = tx.clone();
                let waker = waker.clone();
                jobs.spawn(async move {
                    // Restored work is bounded by existing Pane ownership. Wait
                    // on the semaphore without queuing another blocking thread.
                    let permit = match permit {
                        Some(permit) => Some(permit),
                        None => PROVIDER_RESOLUTION_SLOTS.clone().acquire_owned().await.ok(),
                    };
                    let result = tokio::task::spawn_blocking(move || {
                        let _permit = permit.ok_or("Provider discovery stopped")?;
                        crate::server::native_resume::resolve(&provider, argv, &search_path)
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    if tx
                        .send(AgentToCore::NativeResumeResolved { request, result })
                        .is_ok()
                    {
                        let _ = waker.wake();
                    }
                });
                None
            }
            CoreToAgent::TimelineResume {
                name,
                sequence,
                requester,
            } => {
                let tx = tx.clone();
                let waker = waker.clone();
                jobs.spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        crate::timeline::resume(&name, sequence).map_err(|e| e.to_string())
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                    if tx
                        .send(AgentToCore::TimelineResumeReady { requester, result })
                        .is_ok()
                    {
                        let _ = waker.wake();
                    }
                });
                None
            }
            CoreToAgent::RunGraphHistory {
                name,
                run,
                task_id,
                through,
                generation,
            } => {
                let tx = tx.clone();
                let waker = waker.clone();
                jobs.spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        crate::graph_history::read(&name, run, task_id, through)
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    if tx
                        .send(AgentToCore::RunGraphHistoryLoaded {
                            run,
                            generation,
                            result,
                        })
                        .is_ok()
                    {
                        let _ = waker.wake();
                    }
                });
                None
            }
            CoreToAgent::TimelineWatch { enabled } => {
                timeline_watch = enabled;
                if !enabled {
                    view_queries.clear();
                }
                None
            }
            CoreToAgent::OverwatchPruneRead {
                name,
                through,
                connection,
                id,
                expected_sequence,
                expected_date,
                projects,
                confirmed,
            } => {
                let timeline = Arc::clone(&timeline);
                let tx = tx.clone();
                let waker = waker.clone();
                jobs.spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        timeline
                            .lock()
                            .map_err(|_| "Timeline worker unavailable".to_owned())?
                            .query(&name, "today", "", None, through)
                            .map_err(|e| e.to_string())
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                    if tx
                        .send(AgentToCore::OverwatchPruneReady {
                            connection,
                            id,
                            expected_sequence,
                            expected_date,
                            projects,
                            confirmed,
                            result,
                        })
                        .is_ok()
                    {
                        let _ = waker.wake();
                    }
                });
                None
            }
            CoreToAgent::TimelineQuery {
                name,
                date,
                filter,
                before,
                through,
                requester,
            } => {
                if let uniterm_proto::TimelineRequester::View { generation } = requester {
                    view_queries.submit(
                        today_queries::Query {
                            name,
                            date,
                            filter,
                            before,
                            through,
                            generation,
                        },
                        &timeline,
                        &jobs,
                        &tx,
                        &waker,
                    );
                    continue;
                }
                let timeline = Arc::clone(&timeline);
                let tx = tx.clone();
                let waker = waker.clone();
                jobs.spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        timeline
                            .lock()
                            .map_err(|_| "Timeline index worker failed".to_owned())?
                            .query(&name, &date, &filter, before, through)
                            .map_err(|e| e.to_string())
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                    if tx
                        .send(AgentToCore::TimelineLoaded { requester, result })
                        .is_ok()
                    {
                        let _ = waker.wake();
                    }
                });
                None
            }
            CoreToAgent::EventRename { request, old, new } => {
                let (reply, owner) = persistence.rename_events(request, old, new).await;
                staged_rename.take();
                if let Some(owner) = owner {
                    inbox.restore_store_name(&owner);
                } else {
                    inbox.storage_owner_unknown();
                }
                reply
            }
            CoreToAgent::EventDelete { name } => persistence.delete_events(name).await,
            CoreToAgent::WorkspaceCatalogAppend { name, line } => {
                persistence.append_catalog(name, line).await
            }
            CoreToAgent::WorkspaceCatalogRename { old, new } => {
                persistence.rename_catalog(old, new).await
            }
            CoreToAgent::WorkspaceCatalogQuery { client } => {
                let entries = tokio::task::spawn_blocking(workspace_catalog_snapshot)
                    .await
                    .unwrap_or_default();
                Some(AgentToCore::WorkspaceCatalogState { client, entries })
            }
            CoreToAgent::TaskTrackingSet { enabled } => {
                native_sessions.set_task_tracking(enabled);
                None
            }
            CoreToAgent::AgentSessionWatch {
                pane,
                foreground_pid,
                provider,
                session_id,
                transcript_path,
            } => {
                native_sessions.observe(
                    pane,
                    foreground_pid,
                    provider,
                    session_id.map(|id| (id, transcript_path)),
                );
                None
            }
            CoreToAgent::PaneProcessName { pane, pid } => {
                let name = tokio::task::spawn_blocking(move || {
                    process_command(pid).and_then(|command| {
                        let program = command.split_whitespace().next()?;
                        std::path::Path::new(program)
                            .file_name()
                            .map(|name| name.to_string_lossy().chars().take(80).collect())
                    })
                })
                .await
                .ok()
                .flatten();
                Some(AgentToCore::PaneProcessName { pane, pid, name })
            }
            CoreToAgent::PaneEvidence {
                pane,
                foreground_pid,
                process_changed,
                tail,
                title,
                bound_agent,
            } => {
                if let Some(provider) = bound_agent.as_ref() {
                    native_sessions.observe(pane, foreground_pid, provider.clone(), None);
                } else if process_changed {
                    native_sessions.forget(pane);
                }
                let providers = providers.clone();
                let process = if let Some(pid) = foreground_pid {
                    let key = (pane, pid);
                    if process_changed || !process_cache.contains_key(&key) {
                        let providers = providers.clone();
                        let found = tokio::task::spawn_blocking(move || {
                            detect_process(&providers, pid)
                                .map(|found| found.with_invocation(Some(pid)))
                        })
                        .await
                        .expect("provider process evidence");
                        process_cache.retain(|(tracked, _), _| *tracked != pane);
                        // A launcher can exec an agent without changing its PID.
                        // Retry misses on the next changed screen/title, never
                        // on an idle timer. Only confirmed identities are cached.
                        if let Some(found) = &found {
                            process_cache.insert(key, found.clone());
                        }
                        found
                    } else {
                        process_cache.get(&key).cloned()
                    }
                } else {
                    None
                };
                tokio::task::spawn_blocking(move || {
                    let process_agent = process.as_ref().and_then(|found| found.agent.clone());
                    let agent = process_agent.clone().or(bound_agent);
                    let screen = agent
                        .as_deref()
                        .and_then(|agent| providers.screen(agent, &tail, &title))
                        .map(|found| found.with_invocation(foreground_pid));
                    let log = agent
                        .as_deref()
                        .and_then(|agent| providers.log(agent))
                        .map(|found| found.with_invocation(foreground_pid));
                    // A visible permission/question is safety-critical and may
                    // supersede a stale log. Otherwise native structured logs
                    // outrank grid heuristics, which outrank process identity.
                    let screen_needs_human = screen
                        .as_ref()
                        .and_then(|found| found.status)
                        .is_some_and(AgentStatus::needs_human);
                    match (process, log, screen, screen_needs_human) {
                        (_, _, Some(screen), true) => Some(AgentToCore::AgentDetected {
                            pane,
                            foreground_pid,
                            process_agent,
                            agent: screen.agent,
                            status: screen.status,
                            authority: uniterm_proto::DetectionAuthority::Grid,
                            evidence: screen.evidence,
                            provenance: screen.provenance,
                        }),
                        (_, Some(log), _, false) => Some(AgentToCore::AgentDetected {
                            pane,
                            foreground_pid,
                            process_agent,
                            agent: log.agent,
                            status: log.status,
                            authority: uniterm_proto::DetectionAuthority::Log,
                            evidence: log.evidence,
                            provenance: log.provenance,
                        }),
                        (_, None, Some(screen), false) => Some(AgentToCore::AgentDetected {
                            pane,
                            foreground_pid,
                            process_agent,
                            agent: screen.agent,
                            status: screen.status,
                            authority: uniterm_proto::DetectionAuthority::Grid,
                            evidence: screen.evidence,
                            provenance: screen.provenance,
                        }),
                        (Some(process), None, None, false) => Some(AgentToCore::AgentDetected {
                            pane,
                            foreground_pid,
                            process_agent,
                            agent: process.agent,
                            status: process.status,
                            authority: uniterm_proto::DetectionAuthority::Process,
                            evidence: process.evidence,
                            provenance: process.provenance,
                        }),
                        (None, None, None, false) => None,
                        (_, _, _, true) => unreachable!("human evidence includes a screen match"),
                    }
                })
                .await
                .expect("provider evidence")
            }
            CoreToAgent::DevServerDiscover { pane, session } => {
                let providers = providers.clone();
                let tx = tx.clone();
                let waker = waker.clone();
                jobs.spawn(async move {
                    let ports = tokio::task::spawn_blocking(move || {
                        crate::dev_server::discover(session, &providers)
                    })
                    .await
                    .unwrap_or_default();
                    if tx
                        .send(AgentToCore::DevServerDiscovery {
                            pane,
                            session,
                            ports,
                        })
                        .is_ok()
                    {
                        let _ = waker.wake();
                    }
                });
                None
            }
            CoreToAgent::DevServerEvidence { pane, tail } => {
                let matches =
                    tokio::task::spawn_blocking(move || crate::dev_server::detect_servers(&tail))
                        .await
                        .expect("development server detection");
                let mut servers = Vec::with_capacity(matches.len());
                for server in matches {
                    let key = (pane, server.port);
                    if dev_probe_ports.contains(&key) {
                        continue;
                    }
                    if crate::dev_server::probe_port(server.port).await
                        == crate::dev_server::PortProbe::Listening
                    {
                        servers.push(server);
                    }
                }
                for server in &servers {
                    let key = (pane, server.port);
                    dev_probe_ports.insert(key);
                    let replace = dev_probes.get(&key).is_none_or(|task| task.is_finished());
                    if dev_watch_active && replace {
                        if let Some(old) = dev_probes.remove(&key) {
                            old.abort();
                        }
                        dev_probes.insert(
                            key,
                            spawn_dev_server_probe(pane, server.port, tx.clone(), waker.clone()),
                        );
                    }
                }
                (!servers.is_empty()).then_some(AgentToCore::DevServersDetected { pane, servers })
            }
            CoreToAgent::DevServerRestore { ports } => {
                dev_probe_ports.extend(ports);
                None
            }
            CoreToAgent::DevServerWatchSet { active } => {
                dev_watch_active = active;
                if active {
                    for key in dev_probe_ports.iter().copied() {
                        let replace = dev_probes
                            .get(&key)
                            .is_none_or(tokio::task::JoinHandle::is_finished);
                        if replace {
                            if let Some(old) = dev_probes.remove(&key) {
                                old.abort();
                            }
                            dev_probes.insert(
                                key,
                                spawn_dev_server_probe(key.0, key.1, tx.clone(), waker.clone()),
                            );
                        }
                    }
                } else {
                    for (_, task) in dev_probes.drain() {
                        task.abort();
                    }
                }
                None
            }
            CoreToAgent::DevServerForget { pane, port } => {
                let key = (pane, port);
                dev_probe_ports.remove(&key);
                if let Some(task) = dev_probes.remove(&key) {
                    task.abort();
                }
                None
            }
            CoreToAgent::DevServerStop {
                pane,
                port,
                detected,
                session,
            } => {
                let tx = tx.clone();
                let waker = waker.clone();
                jobs.spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        crate::dev_server::stop_listener(session, port)
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    let error = match result {
                        Err(error) => Some(error),
                        Ok(())
                            if crate::dev_server::probe_port(port).await
                                == crate::dev_server::PortProbe::Refused =>
                        {
                            None
                        }
                        Ok(()) => Some(
                            "The port is still listening or could not be verified closed".into(),
                        ),
                    };
                    if tx
                        .send(AgentToCore::DevServerStopFinished {
                            pane,
                            port,
                            detected,
                            error,
                        })
                        .is_ok()
                    {
                        let _ = waker.wake();
                    }
                });
                None
            }
            CoreToAgent::SystemNotification { title, body } => {
                let _ =
                    tokio::task::spawn_blocking(move || system_notification(&title, &body)).await;
                None
            }
            CoreToAgent::FileList {
                project,
                root,
                directory,
            } => Some(
                tokio::task::spawn_blocking(move || {
                    let result = list_project_directory(&root, &directory);
                    AgentToCore::FileListing {
                        project,
                        root,
                        directory,
                        entries: result
                            .as_ref()
                            .map(|(entries, _)| entries.clone())
                            .unwrap_or_default(),
                        truncated: result.as_ref().is_ok_and(|(_, truncated)| *truncated),
                        error: result.err().map(|error| error.to_string()),
                    }
                })
                .await
                .expect("file directory list"),
            ),
            CoreToAgent::OmarchyThemeWatch {
                enabled,
                generation,
            } => {
                // Discovery belongs to the explicit server configuration path:
                // bare runtimes must not probe the host or emit unsolicited replies.
                if !omarchy_discovered {
                    omarchy = omarchy::Service::discover().await;
                    omarchy_discovered = true;
                    if omarchy.available() && tx.send(AgentToCore::OmarchyAvailable).is_ok() {
                        let _ = waker.wake();
                    }
                }
                omarchy.configure(enabled, generation, tx.clone(), waker.clone());
                None
            }
            CoreToAgent::FileManagerOpen {
                project,
                root,
                directory,
            } => {
                let tx = tx.clone();
                let waker = waker.clone();
                jobs.spawn(async move {
                    let error = files::open_file_manager(&root, &directory)
                        .await
                        .err()
                        .map(|error| format!("Could not open file manager: {error}"));
                    if tx
                        .send(AgentToCore::FileManagerOpened {
                            project,
                            root,
                            error,
                        })
                        .is_ok()
                    {
                        let _ = waker.wake();
                    }
                });
                None
            }
            CoreToAgent::FileMutate {
                project,
                root,
                operation,
            } => Some(
                tokio::task::spawn_blocking(move || {
                    let directory = operation_parent(&operation);
                    AgentToCore::FileMutationDone {
                        project,
                        directory,
                        error: mutate_project_file(&root, operation)
                            .err()
                            .map(|error| error.to_string()),
                        root,
                    }
                })
                .await
                .expect("file mutation"),
            ),
            CoreToAgent::ArtifactValidate {
                kind,
                task_id,
                token,
                project_root,
                expected,
                reported,
            } => {
                let worker = tokio::task::spawn_blocking(move || {
                    let result = validate_artifacts(&project_root, &expected, &reported);
                    (
                        result.as_ref().cloned().unwrap_or_default(),
                        result.err().map(|error| error.to_string()),
                    )
                });
                let (artifacts, error) =
                    match tokio::time::timeout(Duration::from_secs(25), worker).await {
                        Ok(Ok(result)) => result,
                        Ok(Err(error)) => (
                            Vec::new(),
                            Some(format!("artifact validator failed: {error}")),
                        ),
                        Err(_) => (Vec::new(), Some("artifact validation timed out".into())),
                    };
                Some(AgentToCore::ArtifactValidated {
                    kind,
                    task_id,
                    token,
                    artifacts,
                    error,
                })
            }
            CoreToAgent::ArtifactWatchSet { projects } => {
                set_artifact_watches(&mut artifact_watchers, projects, tx.clone(), waker.clone());
                None
            }
            CoreToAgent::ArtifactObserve {
                artifact,
                project_root,
                claim,
            } => Some(
                tokio::task::spawn_blocking(move || {
                    match observe_artifact(&project_root, &claim) {
                        Ok(Some(observation)) => AgentToCore::ArtifactObserved {
                            artifact,
                            project_root,
                            observation: Some(observation),
                            missing: false,
                            error: None,
                        },
                        Ok(None) => AgentToCore::ArtifactObserved {
                            artifact,
                            project_root,
                            observation: None,
                            missing: true,
                            error: None,
                        },
                        Err(error) => AgentToCore::ArtifactObserved {
                            artifact,
                            project_root,
                            observation: None,
                            missing: false,
                            error: Some(error.to_string()),
                        },
                    }
                })
                .await
                .expect("artifact observation"),
            ),
            CoreToAgent::RelayCheckpointCreate {
                task_id,
                token,
                project_root,
            } => Some(
                tokio::task::spawn_blocking(move || {
                    let result = create_git_checkpoint(&project_root);
                    AgentToCore::RelayCheckpointCreated {
                        task_id,
                        token,
                        checkpoint: result.as_ref().ok().cloned(),
                        error: result.err().map(|error| error.to_string()),
                    }
                })
                .await
                .expect("relay checkpoint creation"),
            ),
            CoreToAgent::RelayCheckpointRollback {
                waiting_id,
                task_id,
                project_root,
                checkpoint,
            } => Some(
                tokio::task::spawn_blocking(move || {
                    let error = rollback_git_checkpoint(&project_root, &checkpoint)
                        .err()
                        .map(|error| error.to_string());
                    AgentToCore::RelayCheckpointRolledBack {
                        waiting_id,
                        task_id,
                        checkpoint,
                        error,
                    }
                })
                .await
                .expect("relay checkpoint rollback"),
            ),
            CoreToAgent::FileWatchSet {
                project,
                root,
                directories,
            } => {
                set_project_watches(
                    &mut file_watchers,
                    project,
                    &root,
                    &directories,
                    tx.clone(),
                    waker.clone(),
                );
                None
            }
            CoreToAgent::GitChangeWatchSet { project, root } => {
                git_watchers.set(project, root);
                None
            }
        };

        if let Some(reply) = reply {
            if tx.send(reply).is_ok() {
                // Wake the core loop so it drains us on its next tick.
                let _ = waker.wake();
            }
        }
    }
    preview_worker.abort();
    // A normal stop keeps posts whose coalesced write was still pending. An
    // engine that handed its Workspace off leaves the store to its successor.
    if let Some(transfer) = staged_rename {
        // The core stopped before publishing this rename. Its shutdown handle
        // retains both names until the worker restores the original files.
        match transfer.rollback() {
            Ok(()) => inbox.restore_store_name(&transfer.old),
            Err(error) => {
                eprintln!("uniterm: could not roll back staged Workspace rename: {error}")
            }
        }
    }
    inbox.shutdown();
}

struct InboxRename {
    old: String,
    new: String,
    socket: PathBuf,
}

impl InboxRename {
    fn destination(&self) -> PathBuf {
        self.socket.with_file_name(format!("{}.sock", self.new))
    }

    fn stage(&self) -> std::io::Result<()> {
        crate::privacy::verify_rename(&self.old, &self.new)?;
        // Keep the source board in its original directory until the event
        // writer is ready to publish. Both names remain exclusively claimed.
        std::fs::rename(&self.socket, self.destination())
    }

    fn rollback(&self) -> std::io::Result<()> {
        std::fs::rename(self.destination(), &self.socket)
    }
}

fn spawn_dev_server_probe(
    pane: PaneId,
    port: u16,
    tx: Sender<AgentToCore>,
    waker: Arc<Waker>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut liveness = crate::dev_server::LivenessState::new();
        loop {
            tokio::time::sleep(crate::dev_server::PROBE_INTERVAL).await;
            let probe = crate::dev_server::probe_port(port).await;
            if !liveness.observe(probe) {
                continue;
            }
            if tx.send(AgentToCore::DevServerDown { pane, port }).is_ok() {
                let _ = waker.wake();
            }
            break;
        }
    })
}

fn create_git_checkpoint(project_root: &str) -> std::io::Result<String> {
    let root = std::fs::canonicalize(project_root)?;
    let top = git_output(&root, &["rev-parse", "--show-toplevel"])?;
    let repository = std::fs::canonicalize(top.trim())?;
    if !root.starts_with(&repository) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Project root is outside Git's authoritative repository root",
        ));
    }
    let created = git_output(&root, &["stash", "create", "uniterm relay checkpoint"])?;
    let checkpoint = if created.trim().is_empty() {
        git_output(&root, &["rev-parse", "HEAD"])?
    } else {
        created
    };
    let checkpoint = checkpoint.trim().to_string();
    if checkpoint.len() < 40 || !checkpoint.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Git returned an invalid checkpoint object id",
        ));
    }
    git_status(
        &root,
        &["cat-file", "-e", &format!("{checkpoint}^{{commit}}")],
    )?;
    Ok(checkpoint)
}

fn rollback_git_checkpoint(project_root: &str, checkpoint: &str) -> std::io::Result<()> {
    let root = std::fs::canonicalize(project_root)?;
    if checkpoint.len() < 40 || !checkpoint.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid checkpoint object id",
        ));
    }
    git_status(
        &root,
        &["cat-file", "-e", &format!("{checkpoint}^{{commit}}")],
    )?;
    // This explicit user action restores tracked files and the index for the
    // Project path without moving the current branch. Untracked files are
    // intentionally retained rather than deleted implicitly.
    git_status(&root, &["checkout", checkpoint, "--", "."])?;
    git_status(&root, &["diff", "--quiet", checkpoint, "--", "."])
}

fn git_output(root: &Path, arguments: &[&str]) -> std::io::Result<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(arguments)
        .output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn git_status(root: &Path, arguments: &[&str]) -> std::io::Result<()> {
    git_output(root, arguments).map(|_| ())
}

#[cfg(target_os = "macos")]
fn system_notification(title: &str, body: &str) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let status = Command::new("terminal-notifier")
        .args(["-title", title, "-message", body])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if status.is_ok_and(|status| status.success()) {
        return Ok(());
    }
    Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg("on run argv")
        .arg("-e")
        .arg("display notification (item 2 of argv) with title (item 1 of argv)")
        .arg("-e")
        .arg("end run")
        .arg(title)
        .arg(body)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|_| ())
}

#[cfg(target_os = "linux")]
fn system_notification(title: &str, body: &str) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return Ok(());
    }
    Command::new("notify-send")
        .arg("--")
        .arg(title)
        .arg(body)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|_| ())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn system_notification(_title: &str, _body: &str) -> std::io::Result<()> {
    Ok(())
}

/// Resolve launcher descendants only when the group leader is not itself a
/// provider. Child walks are bounded and happen only after changed evidence.
fn detect_process(
    providers: &crate::providers::Catalog,
    pid: i32,
) -> Option<crate::providers::Match> {
    if let Some(found) = process_identity(providers, pid) {
        return Some(found);
    }
    #[cfg(target_os = "linux")]
    for child in crate::providers::sessions::process_family(pid)
        .into_iter()
        .skip(1)
    {
        if let Some(found) = process_identity(providers, child) {
            return Some(found);
        }
    }
    None
}

fn process_identity(
    providers: &crate::providers::Catalog,
    pid: i32,
) -> Option<crate::providers::Match> {
    // argv[0] can be a shared alias (Grok and Cursor both install `agent`).
    // The kernel executable target wins over that name and over hook claims.
    let executable = crate::process_watch::executable_path(pid);
    if let Some(found) = executable
        .as_ref()
        .and_then(|path| providers.process(path.to_string_lossy().trim_end_matches(" (deleted)")))
    {
        return Some(found);
    }
    let command = process_command(pid)?;
    if let Some(program) = executable
        .as_deref()
        .and_then(|exe| crate::providers::packaged_process_identity(exe, &command))
    {
        return providers.process(program);
    }
    if let Some(program) = command
        .split_whitespace()
        .next()
        .filter(|word| word.contains('/'))
    {
        if let Some(found) = std::fs::canonicalize(program)
            .ok()
            .and_then(|path| providers.process(&path.to_string_lossy()))
        {
            return Some(found);
        }
    }
    providers.process(&command)
}

#[cfg(target_os = "linux")]
pub(crate) fn process_command(pid: i32) -> Option<String> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let text = String::from_utf8_lossy(&bytes).replace('\0', " ");
    (!text.trim().is_empty()).then(|| text.trim().to_string())
}

#[cfg(target_os = "macos")]
pub(crate) fn process_command(pid: i32) -> Option<String> {
    crate::process_watch::command_line(pid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_command(_pid: i32) -> Option<String> {
    None
}

fn save_config_atomic(text: &str) -> std::io::Result<()> {
    let path = crate::server::config_path().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "HOME and XDG_CONFIG_HOME are unset",
        )
    })?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let merged = merge_config_text(&existing, text);
    let temporary = path.with_extension("conf.tmp");
    std::fs::write(&temporary, merged)?;
    std::fs::rename(temporary, path)
}

/// Launch a GUI editor without allocating a PTY or waiting in the command
/// dispatcher. Tokio reaps this exact child on exit, including launchers that
/// keep running for the lifetime of their application.
async fn launch_external_editor(command: &str, path: &str, cwd: &str) -> Result<(), String> {
    let words =
        shell_words::split(command).map_err(|error| format!("Invalid editor command: {error}"))?;
    let program = words
        .first()
        .ok_or_else(|| "Editor command is empty".to_string())?;
    let status = tokio::process::Command::new(program)
        .args(&words[1..])
        .arg(path)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .status()
        .await
        .map_err(|error| format!("Could not launch editor: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Editor exited with {status}"))
    }
}

fn editor_reuses_tab(command: &str) -> bool {
    let Ok(words) = shell_words::split(command) else {
        return false;
    };
    let Some(program) = words
        .first()
        .and_then(|word| std::path::Path::new(word).file_name())
    else {
        return false;
    };
    !matches!(
        program.to_str(),
        Some(
            "code"
                | "code-insiders"
                | "codium"
                | "cursor"
                | "zed"
                | "zeditor"
                | "subl"
                | "sublime_text"
                | "open"
                | "xdg-open"
        )
    )
}

fn validate_editor_command(command: &str) -> Result<(), String> {
    if command.len() > 512 {
        return Err("editor commands are limited to 512 bytes".into());
    }
    let words = shell_words::split(command).map_err(|error| format!("invalid command: {error}"))?;
    let program = words
        .first()
        .filter(|program| !program.is_empty())
        .ok_or_else(|| "editor command is empty".to_string())?;
    if crate::workflow::on_path(program) {
        Ok(())
    } else {
        Err(format!(
            "editor executable '{program}' was not found on PATH"
        ))
    }
}

fn validate_editor_commands(
    editor: &str,
    rules: &[uniterm_core::EditorRule],
) -> Result<(), String> {
    validate_editor_command(editor).map_err(|error| format!("Default editor: {error}"))?;
    for rule in rules {
        validate_editor_command(&rule.command)
            .map_err(|error| format!("Editor for .{}: {error}", rule.extension))?;
    }
    Ok(())
}

/// Replace Settings-owned keys while retaining comments and advanced keys a
/// user maintains by hand. This keeps the graphical surface and the config
/// file as two views of one schema without treating the modal as the owner of
/// the entire file.
fn merge_config_text(existing: &str, canonical: &str) -> String {
    let settings: Vec<(&str, &str)> = canonical.lines().filter_map(config_assignment).collect();
    let mut seen = std::collections::HashSet::new();
    let mut output = String::new();

    for line in existing.lines() {
        let Some((key, _)) = config_assignment(line) else {
            output.push_str(line);
            output.push('\n');
            continue;
        };
        if repeated_settings_key(key) {
            continue;
        }
        let Some((_, value)) = settings.iter().find(|(setting, _)| *setting == key) else {
            if key.starts_with("editor.") {
                continue;
            }
            output.push_str(line);
            output.push('\n');
            continue;
        };
        let comment = line
            .split_once('=')
            .and_then(|(_, rhs)| inline_comment(rhs))
            .unwrap_or("");
        output.push_str(key);
        output.push_str(" = ");
        output.push_str(value);
        output.push_str(comment);
        output.push('\n');
        seen.insert(key);
    }

    if !output.is_empty() && !output.ends_with("\n\n") {
        output.push('\n');
    }
    for (key, value) in settings {
        if repeated_settings_key(key) || seen.insert(key) {
            output.push_str(key);
            output.push_str(" = ");
            output.push_str(value);
            output.push('\n');
        }
    }
    output
}

fn repeated_settings_key(key: &str) -> bool {
    key == "guardrail-allowed-project"
}

fn config_assignment(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (key, value) = line.split_once('=')?;
    Some((key.trim(), value.trim()))
}

fn inline_comment(value: &str) -> Option<&str> {
    let bytes = value.as_bytes();
    let index = bytes
        .windows(2)
        .position(|pair| pair[0].is_ascii_whitespace() && pair[1] == b'#')?;
    Some(&value[index..])
}

/// Every registry provider's on-disk facts, in registry order. Runs inside
/// `spawn_blocking` - both probes hit the filesystem.
fn providers_disk_state(search_path: &[String]) -> Vec<uniterm_proto::ProviderDiskState> {
    uniterm_core::agent::PROVIDERS
        .iter()
        .map(|p| uniterm_proto::ProviderDiskState {
            id: p.id.to_string(),
            installed: crate::workflow::resolve_agent_on_search_path(Some(p.id), search_path)
                .is_some(),
            connector: crate::connectors::status(p.id),
        })
        .collect()
}

#[cfg(test)]
mod config_tests {
    use super::*;

    #[test]
    fn connector_update_setting_persists_without_duplicate_or_lost_config() {
        let existing = "# notes\nauto-update-connectors = false # preference\nauto-install-connectors = true\ncustom-key = untouched\n";
        let config = uniterm_core::Config::parse(
            "auto-update-connectors = true\nauto-install-connectors = false\n",
        );
        let merged = merge_config_text(existing, &config.to_text());
        assert!(merged.contains("auto-update-connectors = true # preference"));
        assert_eq!(merged.matches("auto-update-connectors =").count(), 1);
        assert!(merged.contains("custom-key = untouched"));
        assert!(uniterm_core::Config::parse(&merged).auto_update_connectors);
        assert!(!uniterm_core::Config::parse(&merged).auto_install_connectors);
        assert_eq!(merged.matches("auto-install-connectors =").count(), 1);
    }

    #[test]
    fn settings_merge_preserves_comments_and_unknown_keys() {
        let existing =
            "# personal notes\ntheme = nord # readable\nfont-family = Iosevka\nsidebar = false\neditor.md = glow\neditor.rs = vim\n";
        let canonical = "# generated\ntheme = dracula\nsidebar = true\nconfirm-close = false\neditor = nvim\neditor.md = glow --style dark\n";
        let merged = merge_config_text(existing, canonical);
        assert!(merged.contains("# personal notes"));
        assert!(merged.contains("theme = dracula # readable"));
        assert!(merged.contains("font-family = Iosevka"));
        assert!(merged.contains("sidebar = true"));
        assert!(merged.contains("confirm-close = false"));
        assert!(merged.contains("editor = nvim"));
        assert!(merged.contains("editor.md = glow --style dark"));
        assert!(!merged.contains("editor.rs"));
        assert!(!merged.contains("# generated"));
    }

    #[test]
    fn settings_merge_preserves_or_clears_every_allowed_project_selector() {
        let existing = "guardrail-allowed-project = old-a\n\
guardrail-allowed-project = old-b\n\
theme = nord\n";
        let canonical = "theme = dracula\n\
guardrail-allowed-project = api\n\
guardrail-allowed-project = /work/web\n";
        let merged = merge_config_text(existing, canonical);
        assert!(!merged.contains("old-a"));
        assert!(!merged.contains("old-b"));
        assert_eq!(merged.matches("guardrail-allowed-project =").count(), 2);
        assert!(merged.contains("guardrail-allowed-project = api"));
        assert!(merged.contains("guardrail-allowed-project = /work/web"));

        let cleared = merge_config_text(&merged, "theme = dracula\n");
        assert!(!cleared.contains("guardrail-allowed-project"));
    }

    #[test]
    fn editor_validation_parses_arguments_and_rejects_missing_programs() {
        assert!(validate_editor_command("sh -c 'printf ok'").is_ok());
        assert!(validate_editor_command("definitely-not-a-uniterm-editor").is_err());
        assert!(validate_editor_command("'unterminated").is_err());
    }
}

/// The core loop's event surface. In Phase 0 it owns just the waker; Phase 1
/// registers PTY masters and the client socket alongside it.
pub struct CoreLoop {
    poll: Poll,
    events: Events,
    agent: AgentRuntime,
}

impl CoreLoop {
    pub fn new() -> std::io::Result<Self> {
        let poll = Poll::new()?;
        let waker = Arc::new(Waker::new(poll.registry(), WAKER_TOKEN)?);
        let agent = spawn_agent_runtime(waker);
        Ok(CoreLoop {
            poll,
            events: Events::with_capacity(128),
            agent,
        })
    }

    /// Hand a message to the agent runtime.
    pub fn send_to_agent(&self, msg: CoreToAgent) {
        self.agent.send(msg);
    }

    /// Block until an event arrives (or `timeout` elapses), then return any
    /// messages the agent runtime produced.
    ///
    /// Passing `timeout == None` means "sleep until woken" - when there is no
    /// armed render tick and no pending work, the core loop consumes no CPU at
    /// all. That is the zero-idle-wakeup property in `docs/03-system-architecture.md`.
    pub fn tick(&mut self, timeout: Option<Duration>) -> std::io::Result<Vec<AgentToCore>> {
        self.tick_with_poll(timeout, Poll::poll)
    }

    fn tick_with_poll(
        &mut self,
        timeout: Option<Duration>,
        mut poll: impl FnMut(&mut Poll, &mut Events, Option<Duration>) -> std::io::Result<()>,
    ) -> std::io::Result<Vec<AgentToCore>> {
        let deadline = timeout.map(|timeout| std::time::Instant::now() + timeout);
        loop {
            self.agent.check_health()?;
            let replies = self.agent.drain();
            if !replies.is_empty()
                || deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline)
            {
                return Ok(replies);
            }
            if let Err(error) = poll(
                &mut self.poll,
                &mut self.events,
                deadline
                    .map(|deadline| deadline.saturating_duration_since(std::time::Instant::now())),
            ) {
                // Match Server::run_loop: signals are not runtime failures.
                // Keep the original deadline so repeated signals cannot extend it.
                if error.kind() != std::io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use uniterm_proto::PaneId;

    #[test]
    fn core_loop_interrupted_poll_preserves_deadline_and_real_errors() {
        let mut core = CoreLoop::new().expect("core loop");
        let mut calls = 0;
        let replies = core
            .tick_with_poll(Some(Duration::from_millis(20)), |_, _, remaining| {
                calls += 1;
                assert_eq!(calls, 1, "interrupted wait reset its deadline");
                std::thread::sleep(remaining.expect("bounded wait"));
                Err(std::io::ErrorKind::Interrupted.into())
            })
            .expect("interrupted deadline");
        assert!(replies.is_empty());
        assert_eq!(calls, 1);

        let mut calls = 0;
        let error = core
            .tick_with_poll(None, |_, _, remaining| {
                assert!(remaining.is_none(), "idle wait gained a timer");
                calls += 1;
                Err(if calls == 1 {
                    std::io::ErrorKind::Interrupted
                } else {
                    std::io::ErrorKind::BrokenPipe
                }
                .into())
            })
            .expect_err("real errors must propagate");
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(calls, 2);
    }

    #[test]
    fn metadata_timeline_redacts_indexed_work_and_active_carryovers() {
        use uniterm_core::timeline::{TimelineContext, TimelineDay, TimelineEntry, TimelineKind};
        let entry = |sequence, kind| TimelineEntry {
            sequence,
            timestamp_ms: sequence,
            context: TimelineContext::default(),
            invocation: Some(1),
            provider: "codex".into(),
            session_id: Some("session".into()),
            parent_session_id: None,
            parent_invocation: None,
            kind,
            summary: if kind == TimelineKind::Agent {
                "Working".into()
            } else {
                "PRIVATE-NOTE".into()
            },
            work_summary: Some("PRIVATE-SENTINEL-123 repair login".into()),
        };
        let original = TimelineDay {
            entries: vec![
                entry(1, TimelineKind::Agent),
                entry(2, TimelineKind::Note),
                entry(3, TimelineKind::Prompt),
                entry(4, TimelineKind::Agent),
            ],
            active_agents: vec![entry(5, TimelineKind::Agent)],
            times: vec!["1".into(), "2".into(), "3".into(), "4".into()],
            next_before: Some(1),
            ..Default::default()
        };
        let mut public = original.clone();
        redact_timeline(&mut public);
        assert_eq!(public.times, ["1", "4"]);
        assert_eq!(public.entries.len(), 2);
        assert_eq!(public.active_agents.len(), 1);
        assert_eq!(public.next_before, original.next_before);
        assert!(!serde_json::to_string(&public).unwrap().contains("PRIVATE"));
        assert!(serde_json::to_string(&original)
            .unwrap()
            .contains("PRIVATE-SENTINEL"));
        let once = public.clone();
        redact_timeline(&mut public);
        assert_eq!(public, once);
    }

    #[test]
    fn metadata_subscription_and_fleet_exclude_provider_work_labels() {
        let envelope = crate::eventlog::EventEnvelope {
            version: crate::eventlog::EVENT_VERSION,
            sequence: 1,
            timestamp_ms: 1,
            workspace: "fixture".into(),
            event: crate::eventlog::LogEvent::AgentSessionLinked {
                pane: 1,
                provider: "codex".into(),
                session_id: "child".into(),
                parent_session_id: "parent".into(),
                work_summary: Some("PRIVATE-SENTINEL".into()),
            },
        };
        let private = envelope_frame(1, envelope.clone(), false).unwrap();
        let public = envelope_frame(1, envelope, true).unwrap();
        assert!(serde_json::to_string(&private)
            .unwrap()
            .contains("PRIVATE-SENTINEL"));
        assert!(!serde_json::to_string(&public)
            .unwrap()
            .contains("PRIVATE-SENTINEL"));
        let mut details = uniterm_core::AgentDetails::new(Some(1));
        details.summary = Some("PRIVATE-SENTINEL".into());
        redact_details(&mut details);
        assert!(details.summary.is_none());
    }

    #[test]
    fn input_observations_are_redacted_for_metadata_only_subscribers() {
        use crate::eventlog::{EventEnvelope, LogEvent, PaneObservation};
        let envelope = EventEnvelope {
            version: 1,
            sequence: 1,
            timestamp_ms: 1,
            workspace: "fixture".into(),
            event: LogEvent::PaneMetadataSet {
                pane: 1,
                key: String::new(),
                value: String::new(),
                observation: Some(PaneObservation::TerminalInput { unix_minute: 17 }),
            },
        };
        let full =
            serde_json::to_string(&envelope_frame(1, envelope.clone(), false).unwrap()).unwrap();
        assert!(full.contains("TerminalInput"));
        let limited = serde_json::to_string(&envelope_frame(1, envelope, true).unwrap()).unwrap();
        assert!(limited.contains("redacted"));
        assert!(!limited.contains("TerminalInput"));
    }

    #[test]
    fn provider_worker_admission_stays_bounded_after_requester_disconnects() {
        let slots = Arc::new(tokio::sync::Semaphore::new(32));
        let permits: Vec<_> = (0..32)
            .map(|_| try_resolution_slot(&slots).unwrap())
            .collect();
        let (started, ready) = bounded(1);
        let (release, wait) = bounded(1);
        let worker = std::thread::spawn(move || {
            let _permits = permits;
            started.send(()).unwrap();
            wait.recv().unwrap();
        });
        ready.recv().unwrap();
        // Requester ownership is gone, but the independent filesystem work
        // still holds every slot. Reconnect cannot enqueue another worker.
        assert!(try_resolution_slot(&slots).is_none());
        release.send(()).unwrap();
        worker.join().unwrap();
        assert!(try_resolution_slot(&slots).is_some());
    }

    #[test]
    fn shutdown_drains_a_full_reply_channel_and_flushes_ordered_work() {
        // Test transport shutdown independently of cold Tokio/filesystem
        // startup. boundary_round_trips_through_both_runtimes and
        // idle_control_listener_does_not_wake_the_core cover the real runtime.
        let (requests, incoming) = bounded::<CoreToAgent>(1);
        let (replies, outgoing) = bounded(RUNTIME_REPLY_CAPACITY);
        for _ in 0..RUNTIME_REPLY_CAPACITY {
            replies
                .send(AgentToCore::SetAgentStatus {
                    pane: PaneId(0),
                    status: AgentStatus::Working,
                })
                .unwrap();
        }
        let (ready_tx, ready_rx) = bounded(1);
        let (completed_tx, completed_rx) = bounded(1);
        let worker = std::thread::spawn(move || {
            if ready_tx.send(()).is_err() {
                return;
            }
            let mut processed = Vec::new();
            for message in incoming {
                let CoreToAgent::OscAgentEvent { pane, .. } = message else {
                    panic!("unexpected fixture request");
                };
                processed.push(pane);
                if replies
                    .send(AgentToCore::SetAgentStatus {
                        pane,
                        status: AgentStatus::Working,
                    })
                    .is_err()
                {
                    // A failed assertion drops the receiver and releases this
                    // worker even if shutdown reached its bounded timeout.
                    return;
                }
            }
            let _ = completed_tx.send(processed);
        });
        let mut runtime = AgentRuntime {
            activation: None,
            to_agent: requests,
            preview: tokio::sync::mpsc::channel(1).0,
            from_agent: outgoing,
            outbox: std::cell::RefCell::default(),
            thread: Some(worker),
            shutdown_ownership: None,
        };
        ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        for pane in 0..400 {
            runtime.send(CoreToAgent::OscAgentEvent {
                pane: PaneId(pane),
                payload: String::new(),
            });
        }
        runtime.check_health().unwrap();
        assert!(runtime.from_agent.is_full());
        assert!(!runtime.outbox.borrow().is_empty());
        let bound = Duration::from_secs(2);
        let deadline = std::time::Instant::now() + bound;
        runtime.shutdown_with_bound(bound);
        assert!(
            std::time::Instant::now() < deadline,
            "shutdown hit its deadlock bound"
        );
        let processed = completed_rx
            .recv_deadline(deadline)
            .expect("shutdown did not finish ordered work within its bound");
        assert_eq!(processed, (0..400).map(PaneId).collect::<Vec<_>>());
        assert!(runtime.outbox.borrow().is_empty());
        // The join thread drops its ownership receiver only after the worker
        // exits. A timeout return alone must not count as successful shutdown.
        assert!(runtime
            .shutdown_ownership
            .as_ref()
            .unwrap()
            .send(Box::new(()))
            .is_err());
        runtime.drain();
        assert!(matches!(
            runtime.from_agent.try_recv(),
            Err(crossbeam_channel::TryRecvError::Disconnected)
        ));
    }

    fn wait_for_control_request(
        poll: &mut Poll,
        events: &mut Events,
        runtime: &AgentRuntime,
        id: u64,
        timeout: Duration,
    ) -> Option<u64> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() || poll.poll(events, Some(remaining)).is_err() {
                return None;
            }
            if let Some(connection) =
                runtime
                    .drain()
                    .into_iter()
                    .find_map(|message| match message {
                        AgentToCore::ControlRequest {
                            connection,
                            request,
                        } if request.id == id => Some(connection),
                        _ => None,
                    })
            {
                return Some(connection);
            }
        }
    }

    #[test]
    fn large_subscription_catch_up_does_not_stall_control_dispatch() {
        const EVENTS: u64 = 100_000;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        // Short names: the control socket path below must stay under the
        // Unix socket limit even from a long temp directory.
        let workspace = format!("sub-{}-{}", std::process::id(), nonce % 1_000_000);
        let mut bytes = Vec::with_capacity(EVENTS as usize * 150);
        for sequence in 1..=EVENTS {
            let envelope = crate::eventlog::EventEnvelope {
                version: crate::eventlog::EVENT_VERSION,
                sequence,
                timestamp_ms: sequence,
                workspace: workspace.clone(),
                event: crate::eventlog::LogEvent::TaskCreated {
                    id: sequence,
                    title: "responsive catch-up".into(),
                    status: uniterm_core::TaskStatus::Todo,
                },
            };
            serde_json::to_writer(&mut bytes, &envelope).unwrap();
            bytes.push(b'\n');
        }
        let log_path = crate::persist::state_dir().join(format!("{workspace}.log"));
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        crate::persist::open_private_append(&log_path)
            .unwrap()
            .write_all(&bytes)
            .unwrap();

        let root = std::env::temp_dir().join(format!("ut-cu-{}", nonce % 1_000_000));
        std::fs::create_dir_all(&root).unwrap();
        let control_path = root.join(format!("{workspace}.control.sock"));
        let mut poll = Poll::new().unwrap();
        let waker = Arc::new(Waker::new(poll.registry(), WAKER_TOKEN).unwrap());
        let runtime = spawn_agent_runtime_with_control(waker, control_path.clone(), None).unwrap();
        let mut events = Events::with_capacity(8);

        let mut subscriber = std::os::unix::net::UnixStream::connect(&control_path).unwrap();
        serde_json::to_writer(
            &mut subscriber,
            &uniterm_proto::ControlRequest {
                version: uniterm_proto::CONTROL_API_VERSION,
                id: 1,
                workspace: workspace.clone(),
                command: ControlCommand::Subscribe {
                    after_sequence: EVENTS - 10,
                },
            },
        )
        .unwrap();
        subscriber.write_all(b"\n").unwrap();
        let subscriber_connection =
            wait_for_control_request(&mut poll, &mut events, &runtime, 1, Duration::from_secs(2))
                .expect("subscription request");
        runtime.send(CoreToAgent::ControlResponse {
            connection: subscriber_connection,
            response: uniterm_proto::ControlResponse::ok(
                1,
                ControlResult::Subscribed {
                    subscription: subscriber_connection,
                    current_sequence: EVENTS,
                },
            ),
        });

        let mut second = std::os::unix::net::UnixStream::connect(&control_path).unwrap();
        serde_json::to_writer(
            &mut second,
            &uniterm_proto::ControlRequest {
                version: uniterm_proto::CONTROL_API_VERSION,
                id: 2,
                workspace: workspace.clone(),
                command: ControlCommand::Capabilities,
            },
        )
        .unwrap();
        second.write_all(b"\n").unwrap();
        assert!(
            wait_for_control_request(
                &mut poll,
                &mut events,
                &runtime,
                2,
                Duration::from_millis(300),
            )
            .is_some(),
            "large catch-up blocked the control dispatcher"
        );

        drop(runtime);
        crate::eventlog::delete(&workspace).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn subscription_catch_up_precedes_queued_live_events_exactly_once() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace = format!("subscription-order-{}-{nonce}", std::process::id());
        let mut log = crate::eventlog::EventLog::open(&workspace);
        let mut live = None;
        for sequence in 1..=4 {
            let (name, line) = log
                .record(crate::eventlog::LogEvent::TaskCreated {
                    id: sequence,
                    title: format!("task {sequence}"),
                    status: uniterm_core::TaskStatus::Todo,
                })
                .unwrap();
            crate::eventlog::append_line(&name, &line).unwrap();
            if sequence == 4 {
                live = Some(serde_json::from_str::<crate::eventlog::EventEnvelope>(&line).unwrap());
            }
        }

        let (output, mut received) = tokio::sync::mpsc::channel(16);
        let (live_tx, live_rx) = tokio::sync::mpsc::channel(4);
        let (ended, _end_rx) = bounded(1);
        live_tx.try_send(live.unwrap()).unwrap();
        drop(live_tx);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(stream_subscription(SubscriptionStart {
            workspace: workspace.clone(),
            subscription: 7,
            after: 1,
            through: 3,
            output,
            live: live_rx,
            generation: 1,
            token: 1,
            ended,
            metadata_only: false,
        }));

        let sequences: Vec<u64> = std::iter::from_fn(|| received.try_recv().ok())
            .map(|line| serde_json::from_slice::<ControlFrame>(&line).unwrap())
            .filter_map(|frame| match frame {
                ControlFrame::Event(event) => Some(event.sequence),
                _ => None,
            })
            .collect();
        assert_eq!(sequences, [2, 3, 4]);
        crate::eventlog::delete(&workspace).unwrap();
    }

    #[test]
    fn failed_subscription_catch_up_returns_a_structured_stream_error() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let workspace = format!("subscription-error-{}-{nonce}", std::process::id());
        let (output, mut received) = tokio::sync::mpsc::channel(4);
        let (live_tx, live_rx) = tokio::sync::mpsc::channel(1);
        let (ended, end_rx) = bounded(1);
        drop(live_tx);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(stream_subscription(SubscriptionStart {
            workspace,
            subscription: 9,
            after: 0,
            through: 1,
            output,
            live: live_rx,
            generation: 1,
            token: 2,
            ended,
            metadata_only: false,
        }));
        let frame = received
            .try_recv()
            .map(|line| serde_json::from_slice::<ControlFrame>(&line).unwrap())
            .unwrap();
        assert!(matches!(
            frame,
            ControlFrame::StreamError(ControlStreamError {
                subscription: 9,
                ref code,
                ..
            }) if code == "event_stream_unavailable"
        ));
        assert!(matches!(
            end_rx.try_recv().unwrap(),
            SubscriptionEnd {
                token: 2,
                action: SubscriptionEndAction::KeepConnection,
                ..
            }
        ));
    }

    #[test]
    fn idle_control_listener_does_not_wake_the_core() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "uniterm-control-idle-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("control directory");
        let path = root.join("idle.control.sock");

        let mut poll = Poll::new().expect("poll");
        let waker = Arc::new(Waker::new(poll.registry(), WAKER_TOKEN).expect("waker"));
        let runtime =
            spawn_agent_runtime_with_control(waker, path.clone(), None).expect("control runtime");
        assert!(path.exists(), "control socket was not bound");

        // A connected, silent subscriber must not turn shutdown readiness
        // into idle work on either runtime.
        let _idle_client = std::os::unix::net::UnixStream::connect(&path).unwrap();

        let mut events = Events::with_capacity(4);
        poll.poll(&mut events, Some(Duration::from_millis(100)))
            .expect("idle poll");
        assert!(events.is_empty(), "idle control API woke the core loop");

        drop(runtime);
        assert!(!path.exists(), "control socket survived runtime shutdown");
        std::fs::remove_dir_all(root).expect("remove control directory");
    }

    #[test]
    fn boundary_round_trips_through_both_runtimes() {
        // Send an event from the (sync) core side; the (tokio) agent side
        // handles it and wakes us; we drain the reply. This exercises the whole
        // mio<->tokio seam.
        let mut core = CoreLoop::new().expect("core loop");
        core.send_to_agent(CoreToAgent::OscAgentEvent {
            pane: PaneId(7),
            payload: r#"{"event":"prompt_submit"}"#.to_string(),
        });

        // Wait (with a generous timeout so the test can't hang) for the waker.
        let replies = core.tick(Some(Duration::from_secs(5))).expect("tick");

        assert_eq!(replies.len(), 1);
        match &replies[0] {
            AgentToCore::SetAgentStatus { pane, status } => {
                assert_eq!(*pane, PaneId(7));
                assert_eq!(*status, AgentStatus::Working);
            }
            other => panic!("unexpected reply: {other:?}"),
        }
    }

    #[test]
    fn exit_event_maps_to_exited_status() {
        let mut core = CoreLoop::new().expect("core loop");
        core.send_to_agent(CoreToAgent::PtyExited { pane: PaneId(1) });
        let replies = core.tick(Some(Duration::from_secs(5))).expect("tick");
        assert_eq!(replies.len(), 1);
        assert!(matches!(
            replies[0],
            AgentToCore::SetAgentStatus {
                status: AgentStatus::Exited,
                ..
            }
        ));
    }

    #[test]
    fn editor_tab_reuse_excludes_external_launchers() {
        for command in [
            "vi",
            "nvim --clean",
            "nano",
            "glow",
            "'/opt/my tools/vim' -R",
        ] {
            assert!(editor_reuses_tab(command), "{command}");
        }
        for command in [
            "code --wait",
            "/usr/bin/code --reuse-window",
            "code-insiders",
            "codium",
            "cursor",
            "zed",
            "subl",
            "open -a TextEdit",
            "xdg-open",
            "",
            "'unterminated",
        ] {
            assert!(!editor_reuses_tab(command), "{command}");
        }
    }

    #[test]
    fn editor_requests_validate_on_the_runtime_side() {
        let mut core = CoreLoop::new().expect("core loop");
        core.send_to_agent(CoreToAgent::EditorSettingsValidate {
            client: 42,
            editor: "sh".into(),
            editor_rules: vec![uniterm_core::EditorRule {
                extension: "md".into(),
                command: "definitely-not-a-uniterm-editor".into(),
            }],
        });
        let replies = core.tick(Some(Duration::from_secs(5))).expect("tick");
        assert!(matches!(
            replies.as_slice(),
            [AgentToCore::EditorSettingsValidated {
                client: 42,
                error: Some(error),
                ..
            }] if error.contains("Editor for .md")
        ));

        core.send_to_agent(CoreToAgent::EditorOpen {
            project: uniterm_core::ProjectId(3),
            path: "/tmp/readme.md".into(),
            command: "sh -c 'printf ok'".into(),
        });
        let replies = core.tick(Some(Duration::from_secs(5))).expect("tick");
        assert!(matches!(
            replies.as_slice(),
            [AgentToCore::EditorResolved {
                project: uniterm_core::ProjectId(3),
                path,
                error: None,
                ..
            }] if path == "/tmp/readme.md"
        ));
    }

    #[test]
    fn artifact_gate_requires_nonempty_files_inside_the_project() {
        let root = std::env::temp_dir().join(format!(
            "uniterm-artifact-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("plan.md"), b"ready").unwrap();
        std::fs::write(root.join("empty.md"), b"").unwrap();

        let claim = |path: &str| uniterm_proto::ArtifactClaim {
            kind: uniterm_proto::ArtifactKind::Plan,
            path: path.into(),
        };
        let valid = validate_artifacts(&root.to_string_lossy(), &[claim("plan.md")], &[]).unwrap();
        assert_eq!(valid.len(), 1);
        assert_eq!(valid[0].path, "plan.md");
        assert_eq!(valid[0].kind, uniterm_proto::ArtifactKind::Plan);
        assert_eq!(valid[0].size, 5);
        assert_eq!(valid[0].digest.len(), 64);
        assert!(validate_artifacts(&root.to_string_lossy(), &[claim("empty.md")], &[],).is_err());
        assert!(validate_artifacts(&root.to_string_lossy(), &[], &[claim("../outside")],).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn artifact_watch_reobserves_once_then_stays_idle_without_a_timer() {
        let root = std::env::temp_dir().join(format!(
            "uniterm-artifact-watch-idle-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("report.md"), b"ready\n").unwrap();

        let mut core = CoreLoop::new().expect("core loop");
        core.send_to_agent(CoreToAgent::ArtifactWatchSet {
            projects: vec![uniterm_proto::ArtifactWatchProject {
                project: ProjectId(7),
                root: root.to_string_lossy().into_owned(),
                artifacts: vec![uniterm_proto::ArtifactWatchEntry {
                    artifact: uniterm_core::ArtifactId(9),
                    path: "report.md".into(),
                }],
            }],
        });
        let initial = core
            .tick(Some(Duration::from_secs(5)))
            .expect("initial observation");
        assert!(matches!(
            initial.as_slice(),
            [AgentToCore::ArtifactFilesChanged { artifacts }]
                if artifacts == &[uniterm_core::ArtifactId(9)]
        ));

        let idle = core
            .tick(Some(Duration::from_millis(150)))
            .expect("idle artifact watch");
        assert!(idle.is_empty(), "idle artifact watch woke the core");

        // Publish one observable file version. An in-place truncation/write
        // can legitimately expose two versions to inotify before this thread
        // reads the channel, invalidating the exact-one-publication assertion.
        let replacement = root.join("report.next");
        std::fs::write(&replacement, b"updated report\n").unwrap();
        std::fs::rename(replacement, root.join("report.md")).unwrap();
        let changed = core
            .tick(Some(Duration::from_secs(5)))
            .expect("changed artifact watch");
        assert!(
            matches!(
                changed.as_slice(),
                [AgentToCore::ArtifactFilesChanged { artifacts }]
                    if artifacts == &[uniterm_core::ArtifactId(9)]
            ),
            "unexpected artifact observations: {changed:?}"
        );
        std::fs::read(root.join("report.md")).unwrap();
        assert!(core
            .tick(Some(Duration::from_millis(150)))
            .expect("unchanged artifact watch")
            .is_empty());

        drop(core);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn relay_checkpoint_is_cached_only_after_git_can_restore_it() {
        let root = std::env::temp_dir().join(format!(
            "uniterm-checkpoint-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::create_dir_all(&root).unwrap();
        if git_status(&root, &["init"]).is_err() {
            let _ = std::fs::remove_dir_all(root);
            return;
        }
        git_status(&root, &["config", "user.email", "uniterm@example.invalid"]).unwrap();
        git_status(&root, &["config", "user.name", "Uniterm Test"]).unwrap();
        std::fs::write(root.join("tracked.txt"), b"base\n").unwrap();
        git_status(&root, &["add", "tracked.txt"]).unwrap();
        git_status(&root, &["commit", "-m", "base"]).unwrap();
        std::fs::write(root.join("tracked.txt"), b"checkpoint\n").unwrap();

        let checkpoint = create_git_checkpoint(&root.to_string_lossy()).unwrap();
        std::fs::write(root.join("tracked.txt"), b"bad turn\n").unwrap();
        rollback_git_checkpoint(&root.to_string_lossy(), &checkpoint).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("tracked.txt")).unwrap(),
            "checkpoint\n"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn relay_checkpoint_failure_returns_no_false_reference() {
        let root = std::env::temp_dir().join(format!(
            "uniterm-checkpoint-failure-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::create_dir_all(&root).unwrap();
        assert!(create_git_checkpoint(&root.to_string_lossy()).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_event_append_freezes_followups_and_snapshots() {
        let mut core = CoreLoop::new().expect("core loop");
        let name = format!("{}/workspace", "x".repeat(300));
        core.send_to_agent(CoreToAgent::EventAppend {
            name: name.clone(),
            line: "first\n".into(),
        });
        let failed = core
            .tick(Some(Duration::from_secs(5)))
            .expect("failed append");
        assert!(matches!(
            failed.as_slice(),
            [AgentToCore::DurabilityError { operation, .. }] if operation == "event append"
        ));

        core.send_to_agent(CoreToAgent::EventAppend {
            name: name.clone(),
            line: "later\n".into(),
        });
        let skipped = core
            .tick(Some(Duration::from_secs(5)))
            .expect("skipped append");
        assert!(matches!(
            skipped.as_slice(),
            [AgentToCore::DurabilityError { operation, .. }]
                if operation == "event append skipped after prior failure"
        ));

        core.send_to_agent(CoreToAgent::SnapshotSave {
            name,
            snapshot: Box::new(uniterm_proto::checkpoint::Snapshot::new(
                0,
                1,
                ProjectId(1),
                2,
                vec![],
                vec![],
            )),
        });
        let skipped = core
            .tick(Some(Duration::from_secs(5)))
            .expect("skipped snapshot");
        assert!(matches!(
            skipped.as_slice(),
            [AgentToCore::CheckpointFinished { error: Some((operation, _)), .. }]
                if operation == "snapshot skipped after event-log failure"
        ));
    }

    #[test]
    fn web_server_probe_is_armed_by_evidence_and_disarms_when_down() {
        let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:0") else {
            return;
        };
        let port = listener.local_addr().expect("listener address").port();
        let mut core = CoreLoop::new().expect("core loop");
        core.send_to_agent(CoreToAgent::DevServerWatchSet { active: true });
        core.send_to_agent(CoreToAgent::DevServerEvidence {
            pane: PaneId(9),
            tail: format!("Server listening on http://localhost:{port}"),
        });
        let detected = core.tick(Some(Duration::from_secs(2))).expect("detection");
        assert!(matches!(
            detected.as_slice(),
            [AgentToCore::DevServersDetected { pane: PaneId(9), servers }]
                if servers.len() == 1 && servers[0].port == port
        ));
        drop(listener);
        let down = core.tick(Some(Duration::from_secs(2))).expect("down probe");
        assert!(matches!(
            down.as_slice(),
            [AgentToCore::DevServerDown { pane: PaneId(9), port: down_port }]
                if *down_port == port
        ));
    }

    #[test]
    fn hidden_web_server_surface_does_not_run_liveness_ticks() {
        let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:0") else {
            return;
        };
        let port = listener.local_addr().expect("listener address").port();
        let mut core = CoreLoop::new().expect("core loop");
        core.send_to_agent(CoreToAgent::DevServerEvidence {
            pane: PaneId(10),
            tail: format!("Server listening on http://localhost:{port}"),
        });
        let detected = core.tick(Some(Duration::from_secs(2))).expect("detection");
        assert!(matches!(
            detected.as_slice(),
            [AgentToCore::DevServersDetected { .. }]
        ));
        drop(listener);

        let hidden = core
            .tick(Some(Duration::from_millis(200)))
            .expect("hidden wait");
        assert!(hidden.is_empty(), "hidden surface performed liveness work");

        core.send_to_agent(CoreToAgent::DevServerWatchSet { active: true });
        let down = core
            .tick(Some(Duration::from_secs(2)))
            .expect("visible probe");
        assert!(matches!(
            down.as_slice(),
            [AgentToCore::DevServerDown { pane: PaneId(10), port: down_port }]
                if *down_port == port
        ));
    }
}
