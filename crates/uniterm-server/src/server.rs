//! The multiplexer server: a single-threaded `mio` event loop that owns the
//! panes, windows, terminal models, and attached clients.
//!
//! A session owns windows, each with a layout tree of panes. All panes
//! (even in background windows) run and update their model; only visible panes
//! in the active window are painted, at their computed offsets - the "inactive
//! panes update their model and draw nothing" property from `docs/03`/`docs/04`.
//! State lives in the server; clients are ephemeral and survive detach.
//!
//! Built-in commands (split, focus, zoom, kill, windows) arrive over the socket
//! from the client's prefix keybindings; the full command language + rebindable
//! keys are M4. Everything runs on one thread, with no async or synchronization
//! lock on the hot path.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{
    DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _,
    PermissionsExt as _,
};
use std::os::unix::io::AsRawFd as _;
use std::path::{Path, PathBuf};

use mio::net::{UnixListener, UnixStream};
use mio::unix::SourceFd;
use mio::{Events, Interest, Poll, Registry, Token};
use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr as _;
use uniterm_core::layout::{neighbor, Layout};
use uniterm_core::{
    AgentStatus, Color, Config, Direction, LayoutNode, PaneId, ProjectId, Rect, SplitDir,
    StatusPosition,
};
use uniterm_proto::{
    encode_frame, ClientMessage, Command, FocusDir, FrameDecoder, MouseKind, PaneAttachRole,
    ServerMessage, SplitAxis, TabMoveDirection, MAX_CLIENT_FRAME, MAX_SERVER_FRAME,
};

use crate::chrome::{self, ObservatoryTab};
use crate::context_menu::{ContextAction, ContextInput, ContextMenu, ContextTarget};
use crate::copymode::{CopyAction, CopyState};
use crate::file_manager::{FileAction, FileManager};
use crate::pty::PtyProcess;
use crate::renderer::Renderer;
use crate::terminal::{MouseMode, Terminal};

mod agent_menu;
mod agents;
mod artifact;
mod cold_restore;
mod observed_tasks;
mod overwatch;
mod overwatch_context;
mod overwatch_prune;
#[path = "server/theme_follow.rs"]
mod theme_follow;
// The chrome-painting half of the server lives in `server/chrome.rs`; the
// module is bound under a different name so `crate::chrome` stays reachable
// from here and from every sibling module's `use super::*`.
#[path = "server/chrome.rs"]
mod chrome_ui;
mod client_checkpoint;
mod control;
mod delegate;
mod dev_servers;
mod event_projection;
mod guardrail;
pub mod handoff;
mod instruction;
mod io;
mod launch;
mod messages;
mod monotonic;
mod mouse;
pub(crate) mod native_resume;
mod orchestration;
mod project_directory;
mod projects;
mod reaper;
mod render_schedule;
mod scrolling;
mod sidebar_labels;
mod sidebar_resize;
mod socket;
mod switcher;
mod tab_project_move;
mod tab_stacks;
#[cfg(test)]
mod test_transport;
mod today;
mod waiting;
mod worktree;

pub use socket::{
    config_path, default_socket_path, load_config, run_server, run_server_with_ready,
    run_server_with_startup, socket_dir, WorkspaceLock,
};

use agents::{
    detection_candidate_can_apply, direct_detection_provenance, evidence_hash, native_resume_args,
    same_detection_provenance,
};
use chrome_ui::sanitize_chrome_text;
use io::set_interest;
use projects::{workspace_layout_definition, workspace_layout_with_panes};
use socket::{
    bind_workspace_listener, prepare_socket_parent, remove_socket_if_unchanged, socket_identity,
};

use orchestration::{
    next_orchestration_deadline, orchestration_token_seed, ActiveRelay, ActiveWorkflow,
    PendingOrchestrationSubmission, PendingPromptDelivery, PendingRelayActivation,
};

/// Longest a stopping server waits for clients to take their final frames.
const CLIENT_DRAIN_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

const LISTENER: Token = Token(0);
/// The agent runtime's waker: the tokio side signals "replies are queued"
/// through it, so the core loop needs no timeout to notice them.
const AGENT_WAKER: Token = Token(1);
/// Client and pane tokens are allocated from here so they never hit LISTENER.
const FIRST_TOKEN: usize = 16;
const MAX_PENDING_INPUT: usize = 8 * 1024 * 1024;
const MAX_PENDING_CLIENT: usize = MAX_SERVER_FRAME as usize + 4;
const MAX_CLIENTS: usize = 128;
const MAX_ACCEPTS_PER_EVENT: usize = 64;
const MAX_CLIENT_MESSAGES_PER_EVENT: usize = 1024;
/// Bytes one PTY or client may deliver per readiness event before the loop
/// moves on. Sockets are drained on write until real backpressure, because a
/// half-written frame gets no further writable edge; reads are different: a
/// process streaming faster than the parser can drain would otherwise keep
/// the single thread inside one `read` loop and starve keystrokes, other
/// Panes, and rendering. A source that hits the budget is queued in
/// `pending_reads` and re-read before the next blocking poll.
const PTY_IO_BUDGET: usize = 256 * 1024;
const MAX_REMOTE_SEARCH_PATH_ENTRIES: usize = 256;
const MAX_REMOTE_SEARCH_PATH_BYTES: usize = 64 * 1024;

fn normalize_remote_search_path(entries: Vec<String>) -> Option<Vec<String>> {
    if entries.is_empty() || entries.len() > MAX_REMOTE_SEARCH_PATH_ENTRIES {
        return None;
    }
    let mut total = 0usize;
    let mut seen = HashSet::new();
    let mut normalized = Vec::with_capacity(entries.len());
    for entry in entries {
        total = total.checked_add(entry.len())?;
        if total > MAX_REMOTE_SEARCH_PATH_BYTES
            || entry.is_empty()
            || entry.as_bytes().contains(&0)
            || !Path::new(&entry).is_absolute()
        {
            return None;
        }
        if seen.insert(entry.clone()) {
            normalized.push(entry);
        }
    }
    (!normalized.is_empty()).then_some(normalized)
}

/// Put a bridge's login-shell directories first without dropping anything the
/// server could already resolve. The search path is process-wide, so a later
/// bridge from a narrower shell must widen what agents are found, never
/// silently remove providers from every other attached client.
fn merge_search_paths(preferred: Vec<String>, existing: &[String]) -> Vec<String> {
    let mut merged = preferred;
    for entry in existing {
        if !merged.iter().any(|known| known == entry) {
            merged.push(entry.clone());
        }
    }
    merged
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileSidebarRows {
    divider: Option<u16>,
    tree_start: u16,
    tree_end: u16,
}

impl FileSidebarRows {
    fn capacity(self) -> usize {
        usize::from(self.tree_end.saturating_sub(self.tree_start))
    }

    fn slot_at(self, row: u16) -> Option<usize> {
        (row >= self.tree_start && row < self.tree_end).then(|| usize::from(row - self.tree_start))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum SidebarScope {
    Project,
    Workspace,
}

impl SidebarScope {
    fn toggle(self) -> SidebarScope {
        match self {
            SidebarScope::Project => SidebarScope::Workspace,
            SidebarScope::Workspace => SidebarScope::Project,
        }
    }

    fn label(self, available: usize) -> &'static str {
        match (self, available >= 17) {
            (SidebarScope::Project, true) => "project",
            (SidebarScope::Workspace, true) => "workspace",
            (SidebarScope::Project, false) => "proj",
            (SidebarScope::Workspace, false) => "all",
        }
    }
}

/// Original durable state retained until a failed Pane can start safely.
struct PaneRecovery {
    saved: crate::persist::PaneSnap<uniterm_core::GridCapture>,
    diagnostic: String,
    retry: bool,
    pending: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Pane {
    /// Recovery diagnostics are chrome, so refit them after terminal reflow.
    /// Ordinary PTY content retains its normal resize and scrollback behavior.
    fn resize_terminal(&mut self, width: u16, height: u16) {
        if (self.term.grid().width(), self.term.grid().height()) == (width.max(1), height.max(1)) {
            return;
        }
        self.term.resize(width, height);
        self.paint_recovery_diagnostic();
    }

    fn paint_recovery_diagnostic(&mut self) {
        let Some(recovery) = &self.recovery else {
            return;
        };
        let lines =
            today::detail_lines(&recovery.diagnostic, usize::from(self.term.grid().width()));
        let height = usize::from(self.term.grid().height());
        let footer = chrome::project_tab_label(
            recovery.diagnostic.lines().last().unwrap_or_default(),
            usize::from(self.term.grid().width()),
            uniterm_core::TabLabelAlignment::Left,
        );
        self.term.feed(b"\x1b[2J\x1b[H");
        for (row, line) in lines.iter().take(height).enumerate() {
            // On short viewports retain the final retry hint as well as the error.
            let line = if row + 1 == height && lines.len() > height && height > 1 {
                &footer
            } else {
                line
            };
            self.term
                .feed(format!("\x1b[{};1H{line}", row + 1).as_bytes());
        }
    }
}

/// One Pane owns its PTY, terminal model, and master readiness token.
/// Its id is the key in `Server::panes`.
struct Pane {
    recovery: Option<PaneRecovery>,
    pty: PtyProcess,
    term: Terminal,
    token: Token,
    state: PaneState,
}

impl std::ops::Deref for Pane {
    type Target = PaneState;

    fn deref(&self) -> &PaneState {
        &self.state
    }
}

impl std::ops::DerefMut for Pane {
    fn deref_mut(&mut self) -> &mut PaneState {
        &mut self.state
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "Self")]
struct PaneState {
    /// Carried by live JSON handoff so transfer does not resample a busy Pane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_input_minute: Option<u64>,
    output_render: render_schedule::OutputRenderSchedule,
    /// Last known working directory, seeded from the authoritative launch
    /// directory and advanced only by cooperative OSC 7 reports.
    ///
    /// macOS has no `/proc/<pid>/cwd`, so keeping this event-driven cache is
    /// what makes crash restore retain Pane paths on every supported host.
    cwd: Option<PathBuf>,
    /// `Some` while this pane is in copy-mode (scrollback/selection/search).
    copy: Option<CopyState>,
    /// The AI agent detected in this pane (via OSC 777), if any - drives the
    /// Agents tab and other Observatory surfaces.
    agent: Option<PaneAgent>,
    foreground_pid: Option<i32>,
    auto_name_enabled: bool,
    #[serde(with = "monotonic::option")]
    process_name_probe: Option<std::time::Instant>,
    last_evidence_hash: u64,
    last_dev_server_evidence_hash: u64,
    dev_discovery_pending: bool,
    dev_discovery_dirty: bool,
    detection_candidate: Option<DetectionCandidate>,
    last_detection: Option<DetectionRecord>,
    metadata: HashMap<String, MetadataValue>,
    input: Vec<u8>,
    input_offset: usize,
    #[serde(skip)]
    pending_paste: Option<io::PendingPaste>,
    /// Exact arguments used for this Pane invocation. Starting a new
    /// invocation replaces this vector so stale overrides cannot leak.
    launch_args: Vec<String>,
    /// Live file-manager editor invocation; never restored into a plain shell.
    editor_file: Option<(ProjectId, String)>,
}

impl serde::Serialize for PaneState {
    fn serialize<S: serde::Serializer>(&self, out: S) -> Result<S::Ok, S::Error> {
        PaneState::serialize(self, out)
    }
}

impl<'de> serde::Deserialize<'de> for PaneState {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        let state = PaneState::deserialize(input)?;
        state.validate().map_err(serde::de::Error::custom)?;
        Ok(state)
    }
}

impl PaneState {
    fn validate(&self) -> std::io::Result<()> {
        if self.input_offset > self.input.len()
            || self.input.len() > MAX_PENDING_INPUT
            || self
                .copy
                .as_ref()
                .is_some_and(|copy| !copy.valid_checkpoint())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid live Pane state",
            ));
        }
        Ok(())
    }
}

/// The agent bound to a pane: its id, signature colour, and reconciled status.
/// Fields are consumed by the sidebar and Observatory surfaces.
#[allow(dead_code)]
#[derive(serde::Serialize, serde::Deserialize)]
struct PaneAgent {
    /// Titles observed before this binding/session cannot name its task.
    title_revision_floor: u64,
    /// Last useful provider title; activity-only titles do not erase the task.
    title_summary: Option<String>,
    id: String,
    color: Color,
    status: AgentStatus,
    authority: uniterm_proto::DetectionAuthority,
    evidence: String,
    provenance: uniterm_proto::DetectionProvenance,
    foreground_pid: Option<i32>,
    /// A command typed into a current Pane has no agent owner until the
    /// requested executable or its named cooperative hook identifies the job.
    awaiting_launch_job: bool,
    /// First binding time for this agent run. Status updates retain it so the
    /// docked Agents rail never reorders a run merely because its state changed.
    #[serde(with = "monotonic")]
    started_at: std::time::Instant,
    session_id: Option<String>,
    resume_command: Vec<String>,
    /// Invocation-scoped details projected from the same OSC 777 events that
    /// are appended to the log (`docs/06-agentic-supervision.md`).
    details: uniterm_core::AgentDetails,
}

/// The binary agent connector hooks run as `ut agent hook` (exported to
/// Panes as `UNITERM_BIN`). Resolved once, at the first spawn, so an upgrade
/// that replaces the file in place still leaves a runnable path; when the
/// path cannot be resolved the hooks fall back to `ut` on `PATH`.
fn hook_binary() -> &'static str {
    static BIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        std::env::current_exe()
            .ok()
            .and_then(|path| path.to_str().map(str::to_string))
            .filter(|path| !path.ends_with(" (deleted)"))
            .unwrap_or_else(|| "ut".into())
    })
}

#[derive(serde::Serialize, serde::Deserialize)]
struct DetectionCandidate {
    status: AgentStatus,
    authority: uniterm_proto::DetectionAuthority,
    evidence: String,
    provenance: uniterm_proto::DetectionProvenance,
    dwell: std::time::Duration,
    #[serde(with = "monotonic")]
    since: std::time::Instant,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct DetectionRecord {
    agent: String,
    status: AgentStatus,
    authority: uniterm_proto::DetectionAuthority,
    evidence: String,
    foreground_pid: Option<i32>,
    provenance: uniterm_proto::DetectionProvenance,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct MetadataValue {
    value: String,
    #[serde(with = "monotonic::option")]
    expires: Option<std::time::Instant>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct AgentToast {
    pane: PaneId,
    title: String,
    body: String,
    #[serde(with = "monotonic")]
    expires: std::time::Instant,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PendingAgentNotification {
    previous: AgentStatus,
    status: AgentStatus,
    #[serde(with = "monotonic")]
    due: std::time::Instant,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct TrackedDevServer {
    label: String,
    url: String,
    detected: u64,
    stopping: bool,
}

/// One window: a layout tree over pane ids, the active pane, and an optional
/// zoomed pane (which, while set, fills the whole window).
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Win {
    /// Keep the secondary row for the original stack member after its children close.
    stack_expanded: bool,

    /// A Pane in the parent Tab; repaired when that Pane moves or closes.
    stack_parent: Option<PaneId>,
    /// Pane arrangement independent of the remembered split tree.
    layout_mode: uniterm_core::layout::PaneLayout,
    layout_scroll: usize,

    /// Stable owner in the Workspace > Project > Tab > Pane hierarchy.
    project: ProjectId,
    layout: LayoutNode,
    active: PaneId,
    zoomed: Option<PaneId>,
    /// User-given name (rename tab), shown as ` i:name ` in the status line.
    name: Option<String>,
}

/// A durable Project under this Workspace. Tabs retain a stable Project id,
/// while their storage indices may shift as other Tabs close.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Project {
    id: ProjectId,
    name: String,
    root: String,
    /// Stable focus memory across mutable Tab storage indices.
    active_pane: Option<PaneId>,
    metadata: HashMap<String, String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
enum PendingControlWait {
    Output {
        pane: PaneId,
        needle: String,
        #[serde(with = "monotonic")]
        deadline: std::time::Instant,
    },
    Agent {
        pane: PaneId,
        status: AgentStatus,
        #[serde(with = "monotonic")]
        deadline: std::time::Instant,
    },
}

enum WorktreeRequester {
    Client(Token),
    ClientWorkspace(Token),
    Control {
        connection: u64,
        id: u64,
    },
    RunForkClient {
        token: Token,
        parent: uniterm_core::RunId,
    },
    RunForkControl {
        connection: u64,
        id: u64,
        parent: uniterm_core::RunId,
    },
}

#[derive(Clone)]
enum PendingChildLaunch {
    Workflow {
        parent: uniterm_core::RunId,
        template: String,
        goal: String,
        role_providers: Vec<uniterm_core::orchestrate::RoleProviderSelection>,
    },
    Relay {
        parent: uniterm_core::RunId,
        goal: String,
        role_providers: Vec<uniterm_core::orchestrate::RoleProviderSelection>,
    },
}

struct PendingWorktree {
    requester: WorktreeRequester,
    operation: uniterm_proto::WorktreeOperation,
    rollback_error: Option<String>,
    child_launch: Option<PendingChildLaunch>,
    launch_resolution: Option<launch::LaunchResolution>,
}

impl PendingControlWait {
    fn deadline(&self) -> std::time::Instant {
        match self {
            PendingControlWait::Output { deadline, .. }
            | PendingControlWait::Agent { deadline, .. } => *deadline,
        }
    }
}

/// One attached client. Clients attach at different times so each keeps an
/// independent renderer (cursor/SGR caches) plus an outbound buffer.
#[derive(serde::Serialize, serde::Deserialize)]
struct DirectAttachment {
    pane: PaneId,
    role: PaneAttachRole,
    last_cursor_visible: Option<bool>,
}

// A slow reader keeps its viewport while any bytes are getting through. If a
// bridge stops draining altogether, let the other terminals use their space.
const VIEWPORT_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ViewportDelivery {
    #[default]
    Ready,
    Waiting(std::time::Instant),
    Stalled,
}

struct Client {
    stream: UnixStream,
    session: ClientSession,
}

impl std::ops::Deref for Client {
    type Target = ClientSession;

    fn deref(&self) -> &ClientSession {
        &self.session
    }
}

impl std::ops::DerefMut for Client {
    fn deref_mut(&mut self) -> &mut ClientSession {
        &mut self.session
    }
}

/// The live Tabs a person saw when choosing a move destination.
struct TabMoveOffer {
    pane: PaneId,
    project: ProjectId,
    /// Each Tab's stack parent and Pane membership, in storage order.
    tabs: Vec<(Option<PaneId>, Vec<PaneId>)>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ClientSession {
    /// The emergency admission slot waits only for the first complete request.
    #[serde(skip)]
    first_request_deadline: Option<std::time::Instant>,
    #[serde(with = "client_checkpoint::decoder")]
    decoder: FrameDecoder,
    keyboard_input: uniterm_core::keyboard::KeyboardInput,
    renderer: Renderer,
    outbuf: Vec<u8>,
    out_offset: usize,
    /// One past the last byte of the queued RenderOps frame, when a render is
    /// actually pending in `outbuf`. Ordinary protocol replies must not make a
    /// later render look superseded.
    render_end: Option<usize>,
    attached: bool,
    /// The SSH bridge announced itself before the first attachment frame.
    remote: bool,
    /// Once a connection requests Pane attach it cannot fall back to
    /// Workspace commands or input, including after a rejected claim.
    direct_only: bool,
    /// A focused Pane stream is independent of the Workspace attach canvas.
    direct: Option<DirectAttachment>,
    /// The client is compositing an overlay: its terminal no longer matches
    /// our render caches, so damage batches must re-emit absolute state.
    overlay: bool,
    /// Suppress the drag and release belonging to a press consumed by a context menu.
    #[serde(skip)]
    context_mouse_pressed: bool,
    cols: u16,
    rows: u16,
    dead: bool,
    /// Render output is supersedable. If the terminal transport is still
    /// draining an older frame, collapse later damage into one authoritative
    /// full repaint instead of growing the queue until the client detaches.
    repaint_pending: bool,
    /// Whether the Exited notice has been queued for this client. It goes out
    /// last, after any collapsed repaint, so a client never exits on it with a
    /// frame still owed.
    exit_notified: bool,
    /// The last frame that still showed a pane which has since closed, kept
    /// for a client whose queue could not take it at the time. It is sent
    /// ahead of any regenerated repaint, which can no longer contain that
    /// pane's output.
    final_frame: Option<Vec<u8>>,
    /// Whether WRITABLE is currently part of this stream's mio interest.
    /// Re-registering an unchanged kqueue filter can strand a raced read edge.
    #[serde(skip)]
    write_interest: bool,
    // Live handoff carries the remaining delay separately from this clock.
    #[serde(skip)]
    viewport_delivery: ViewportDelivery,
    /// At most one event-driven automation wait per control connection.
    pending_wait: Option<PendingControlWait>,
    switcher_subscribed: bool,
    last_switcher: Vec<u8>,
    tasks_subscribed: bool,
    last_tasks: Vec<u8>,
    task_query: uniterm_proto::TaskQuery,
    task_detail: Option<(u64, u64, bool, std::sync::Arc<[u8]>)>,
    /// Send Project removals to open Inbox rails, including between explicit reads.
    #[serde(default)]
    inbox_reader: bool,
    // The optional JSON handoff header carries this generation across binary versions.
    #[serde(skip)]
    inbox_request: u64,
    // Re-read an open Inbox after handoff at the new runtime boundary.
    #[serde(skip)]
    inbox_page: Option<InboxReaderPage>,
    /// Attachment-local opt-in combined local/remote Projects rail.
    #[serde(skip)]
    combined_projects: Option<chrome_ui::CombinedProjectsState>,
    /// Per-attachment vertical scroll offset when `combined_projects` is active.
    #[serde(skip)]
    combined_project_scroll: usize,
    /// The Tab this attachment last opened a context menu on: a Pane in it and
    /// every Pane it held then. Consumed by that menu's "Move to..." and
    /// dropped by any other input.
    #[serde(skip)]
    tab_menu_pane: Option<(PaneId, Vec<PaneId>)>,
    /// The subtree last offered to this attachment. Each choice spends its offer.
    #[serde(skip)]
    tab_move_offer: Option<TabMoveOffer>,
}

impl Default for ClientSession {
    fn default() -> Self {
        Self {
            first_request_deadline: None,
            decoder: FrameDecoder::with_max_frame(MAX_CLIENT_FRAME),
            keyboard_input: Default::default(),
            renderer: Renderer::new(),
            outbuf: Vec::new(),
            out_offset: 0,
            render_end: None,
            attached: false,
            remote: false,
            direct_only: false,
            direct: None,
            overlay: false,
            context_mouse_pressed: false,
            cols: 0,
            rows: 0,
            dead: false,
            repaint_pending: false,
            exit_notified: false,
            final_frame: None,
            write_interest: false,
            viewport_delivery: ViewportDelivery::Ready,
            pending_wait: None,
            switcher_subscribed: false,
            last_switcher: Vec::new(),
            tasks_subscribed: false,
            last_tasks: Vec::new(),
            task_query: Default::default(),
            task_detail: None,
            inbox_reader: false,
            inbox_request: 0,
            inbox_page: None,
            combined_projects: None,
            combined_project_scroll: 0,
            tab_menu_pane: None,
            tab_move_offer: None,
        }
    }
}

/// One outstanding snapshot or one armed, completed Project read per attachment.
struct InboxReaderPage {
    project: ProjectId,
    request: u64,
    loading: bool,
    pending: Option<uniterm_core::inbox::ReaderChanges>,
}

impl Client {
    // A broadcast can discover a dead peer outside its own readiness callback.
    // The loop reaps it before polling again, even if its read side stays open.
    fn disconnect(&mut self) {
        self.dead = true;
        self.viewport_delivery = ViewportDelivery::Ready;
        self.outbuf.clear();
        self.out_offset = 0;
        self.render_end = None;
    }

    fn queue(&mut self, bytes: &[u8]) {
        if self.dead {
            return;
        }
        let pending = self.outbuf.len().saturating_sub(self.out_offset);
        if pending.saturating_add(bytes.len()) > MAX_PENDING_CLIENT {
            self.disconnect();
            let _ = self.stream.shutdown(Shutdown::Both);
            return;
        }
        if self.out_offset != 0 {
            let drained = self.out_offset;
            self.outbuf.drain(..drained);
            self.render_end = self
                .render_end
                .and_then(|end| end.checked_sub(drained))
                .filter(|end| *end != 0);
            self.out_offset = 0;
        }
        self.outbuf.extend_from_slice(bytes);
    }

    /// Queue terminal render output without allowing repaint bursts to evict a
    /// healthy but temporarily backpressured client.
    ///
    /// An incomplete frame already on the stream cannot be removed. Later
    /// render frames are therefore collapsed into one full repaint after that
    /// frame drains. Non-render protocol replies still use [`Self::queue`] and
    /// retain the hard memory bound.
    fn queue_render(&mut self, bytes: &[u8]) {
        if self.dead {
            return;
        }
        if self.render_end.is_some() {
            self.repaint_pending = true;
            return;
        }
        self.queue(bytes);
        if !self.dead {
            self.render_end = Some(self.outbuf.len());
        }
    }

    fn flush(&mut self) {
        // Once render output has been superseded, only an actual writable
        // readiness event may drain the older partial frame. This guarantees
        // the event handler observes the empty transition and schedules the
        // authoritative repaint instead of silently clearing the queue from an
        // unrelated broadcast.
        if self.repaint_pending || self.viewport_delivery == ViewportDelivery::Stalled {
            return;
        }
        self.flush_ready();
    }

    fn flush_ready(&mut self) {
        // mio readiness is edge-triggered on supported Unix pollers. Drain
        // until the socket reports real backpressure; voluntarily stopping at
        // a byte budget can leave an incomplete protocol frame with no future
        // writable edge to finish it.
        while self.out_offset < self.outbuf.len() {
            match self
                .stream
                .write(&self.session.outbuf[self.session.out_offset..])
            {
                Ok(0) => {
                    self.disconnect();
                    return;
                }
                Ok(n) => {
                    self.viewport_delivery = ViewportDelivery::Ready;
                    self.out_offset += n;
                    if self
                        .render_end
                        .is_some_and(|render_end| self.out_offset >= render_end)
                    {
                        self.render_end = None;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if self.viewport_delivery == ViewportDelivery::Ready {
                        self.viewport_delivery = ViewportDelivery::Waiting(
                            std::time::Instant::now() + VIEWPORT_WRITE_TIMEOUT,
                        );
                    }
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.disconnect();
                    return;
                }
            }
        }
        if self.out_offset == self.outbuf.len() {
            self.outbuf.clear();
            self.out_offset = 0;
            self.render_end = None;
        }
    }
    fn wants_write(&self) -> bool {
        !self.dead && self.out_offset < self.outbuf.len()
    }
}

struct PreparingWorkspaceRename {
    new: String,
    ownership: WorkspaceLock,
    requester: Option<Token>,
}

struct PendingWorkspaceRename {
    requester: Option<Token>,
    old: String,
    new: String,
    _ownership: WorkspaceLock,
}

// The listener and both Workspace claims have one lifetime. Keeping them
// together prevents constructing a serving engine from an unclaimed socket.
struct BoundWorkspace {
    control_handoff: Option<(
        uniterm_proto::HandoffControlState,
        crate::eventlog::EventLog,
    )>,
    listener: UnixListener,
    identity: (u64, u64),
    claim: WorkspaceLock,
}

/// The multiplexer server.
pub struct Server {
    upgrade_requester: Option<Token>,
    upgrade_reserve: Vec<std::os::fd::OwnedFd>,
    upgrade_candidate: Option<Box<handoff::Preparation>>,
    listener: UnixListener,
    panes: HashMap<PaneId, Pane>,
    process_names: HashMap<PaneId, (i32, String)>,
    recovery_panes: Vec<PaneId>,
    cold_restore: cold_restore::ColdRestoreQueue,
    // An occupied slot lets a maintenance client list or close Panes even at
    // a fixed hard limit. Replenish it when a client disconnects.
    accept_reserve: Option<std::os::fd::OwnedFd>,
    // An edge-triggered accept may have stopped at the hard descriptor limit.
    accept_blocked_at: Option<usize>,
    accept_after_storage: bool,
    native_resumes: HashMap<u64, native_resume::PendingNativeResume>,
    next_native_resume: u64,
    native_restore_requests: HashMap<PaneId, u64>,
    native_history_controls: std::collections::HashSet<(u64, u64)>,
    // Shared only within the synchronous core, never across the runtime seam.
    recovery_pending: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// File identity to live editor invocation, scoped to this Workspace/Project.
    editor_panes: HashMap<(ProjectId, String), PaneId>,
    pane_tokens: HashMap<Token, PaneId>,
    process_watches: HashMap<Token, (PaneId, crate::process_watch::ProcessWatch)>,
    pane_watches: HashMap<PaneId, Token>,
    windows: Vec<Win>,
    active_window: usize,
    last_active_pane: Option<PaneId>,
    projects: Vec<Project>,
    active_project: ProjectId,
    next_project_id: u64,
    /// Vertical origin of the Projects-only left rail.
    project_scroll: usize,
    sidebar_agent_scope: SidebarScope,
    sidebar_server_scope: SidebarScope,
    /// Persistent right-hand Observatory view and independent viewports.
    observatory_tab: ObservatoryTab,
    observatory_scroll: [usize; 4],
    /// Horizontal origin of the active Project's Tab bar.
    tab_scroll: usize,
    stack_scroll: usize,
    tab_scroll_follow_active: bool,
    /// The active window's computed layout (rects + dividers), refreshed by
    /// [`Server::relayout`]; a zoomed window computes to a single full-area pane.
    current_layout: Layout,
    clients: HashMap<Token, Client>,
    cols: u16,
    rows: u16,
    next_token: usize,
    next_pane_id: u64,
    program: String,
    /// Executable lookup inherited at startup or refreshed by a remote bridge.
    /// Agent launches retain concrete paths so live Workspaces do not depend
    /// on SSH's restricted process environment or an older pane shell.
    agent_search_path: Vec<String>,
    pending_launches: HashMap<u64, launch::PendingLaunch>,
    next_launch_request: u64,
    launch_resolution: Option<launch::LaunchResolution>,
    /// Last outer-terminal title broadcast to attached clients. Output that
    /// leaves the title unchanged must not cost a single byte on any client;
    /// attach and full repaints always send the current title regardless.
    last_broadcast_title: Option<String>,
    /// Last successfully written Workspace definition, acknowledged by the
    /// runtime. Enqueueing a save alone must never suppress retries.
    last_catalog_line: Option<String>,
    /// Latest unacknowledged definition. A return to an older saved layout
    /// must supersede a different definition that is still in flight.
    pending_catalog_line: Option<String>,
    /// Sources that still had readable bytes when their `PTY_IO_BUDGET` ran
    /// out. Edge-triggered readiness never fires again for bytes already
    /// buffered, so they are serviced again before the next blocking poll.
    pending_reads: Vec<Token>,
    /// Reused work list, populated only by visible scrolling damage.
    pending_pane_renders: Vec<PaneId>,
    retiring_ptys: HashMap<Token, reaper::RetiringPty>,
    retiring_exits: HashMap<Token, Token>,
    sock_path: PathBuf,
    socket_identity: (u64, u64),
    /// Held until socket cleanup and runtime flushing have both completed.
    workspace_lock: Option<WorkspaceLock>,
    pending_workspace_renames: HashMap<u64, PendingWorkspaceRename>,
    preparing_workspace_rename: Option<PreparingWorkspaceRename>,
    /// Session name (the socket's stem), shown in the status line.
    name: String,
    /// Machine that owns the panes, resolved once so remote clients see the
    /// server identity without per-frame environment or filesystem work.
    hostname: String,
    config: Config,
    omarchy: theme_follow::State,
    /// The append-only event log (ground truth for the Observatory).
    log: crate::eventlog::EventLog,
    /// Disabled only while the production server reconstructs an existing
    /// Workspace, so its temporary bootstrap Pane cannot pollute history.
    event_writes_enabled: bool,
    /// Durable tasks (AG7), projected from the event log.
    tasks: uniterm_core::TaskList,
    task_owners: HashMap<PaneId, u64>,
    task_evidence: HashMap<PaneId, observed_tasks::Evidence>,
    /// One lazily encoded selection, shared by identical detail readers.
    task_detail_cache: Option<(u64, u64, std::sync::Arc<[u8]>)>,
    tasks_dirty: bool,
    /// Active human-attention items, projected from the same event stream.
    waiting: uniterm_core::WaitingQueue,
    auto_approval: uniterm_core::approval::AutoApproval,
    pending_approval: HashMap<PaneId, waiting::PendingApproval>,
    /// Per-pane delegated answering, scoped to one invocation and process
    /// group. Never restored from the event log: re-arming after a restart
    /// is the human's fresh consent.
    delegated: HashMap<PaneId, delegate::DelegationState>,
    /// Explicit per-invocation opt-outs also override Workspace auto-approval.
    delegation_opt_out: HashMap<PaneId, u64>,

    overwatch: uniterm_core::overwatch::State,
    overwatch_ui_dirty: bool,
    overwatch_visibility_dirty: bool,
    overwatch_focused: bool,
    sidebar_label_reveals: HashMap<Token, sidebar_labels::Reveal>,
    overwatch_due: Option<std::time::Instant>,
    overwatch_check: bool,
    overwatch_generation: u64,
    overwatch_model_requests: HashMap<Token, (u64, String, Vec<String>)>,
    overwatch_model_catalog: Option<uniterm_core::agent_models::ModelCatalog>,
    overwatch_model_context: Option<(String, Vec<String>)>,
    overwatch_start_deadline: Option<std::time::Instant>,
    overwatch_launch_pending: bool,
    overwatch_restore_failed: bool,
    /// Human direction waiting for an exact active agent invocation.
    instructions: uniterm_core::InstructionQueue,
    /// Native run relationships projected from append-only lifecycle events.
    run_graph: uniterm_core::RunGraph,
    /// Last event cursor reflected by the in-memory graph checkpoint.
    run_graph_sequence: u64,
    /// Typed artifact ownership projected from append-only lifecycle events.
    artifacts: uniterm_core::ArtifactLedger,
    /// Last event cursor reflected by the artifact checkpoint.
    artifact_sequence: u64,
    /// Filesystem observations already delegated to the runtime. This keeps
    /// bursty notify events from scheduling duplicate hashes for one Artifact.
    pending_artifact_observations: HashSet<uniterm_core::ArtifactId>,
    /// Artifacts that changed again while an observation was in flight. Each
    /// gets exactly one follow-up observation so coalescing cannot hide the
    /// final filesystem state.
    dirty_artifact_observations: HashSet<uniterm_core::ArtifactId>,
    /// Announced local web servers, kept live by runtime-side TCP probes.
    dev_servers: HashMap<(PaneId, u16), TrackedDevServer>,
    next_dev_server_sequence: u64,
    /// Enabled by the production `run_server` entry point. Direct `Server::bind`
    /// users (primarily isolated protocol tests) do not write machine catalog
    /// entries as a side effect.
    workspace_catalog_enabled: bool,
    /// An in-flight click-drag text selection (S1): selection is always on,
    /// so a press on a pane the app doesn't own arms this, dragging selects,
    /// and release yanks to the clipboard.
    mouse_sel: Option<MouseSel>,
    /// The divider being dragged with the left button, as last drawn; the
    /// drag ends on release.
    divider_drag: Option<uniterm_core::Divider>,
    sidebar_drag: Option<sidebar_resize::Drag>,
    /// Pointer owner, Tab anchor, and grabbed cell within a scrolling thumb.
    scrollbar_drag: Option<(Token, PaneId, u16)>,
    /// A Tab drag is pinned to a Pane, not an ordinal that automation can move.
    tab_drag: Option<(Token, PaneId, (u16, u16))>,
    /// Zoom-out overview (S2): `Some(selected tile)` while every window is
    /// shown as a static tile in a grid; input picks one to switch to.
    overview: Option<usize>,
    today: Option<today::Today>,
    today_landing: Option<(String, uniterm_core::timeline::TimelineDay)>,
    today_generation: u64,
    timeline_invocations: HashMap<PaneId, u64>,
    /// Snapshot-time provenance retained only for successful provider-native resumes.
    restored_invocations: HashMap<PaneId, u64>,
    state_protected: bool,
    /// Live workflow runs (AG5 wired): the pure engine plus the panes its
    /// roles live in. Advanced only by explicit `WorkflowSubmit` events.
    workflows: Vec<ActiveWorkflow>,
    /// Live turn-based relays. Only the active role receives input.
    relays: Vec<ActiveRelay>,
    /// Startup-seeded generator for activation tokens. Tokens are unique
    /// across concurrent workflow and relay runs, not merely within one run.
    orchestration_token_state: u64,
    durability_error: Option<String>,
    journal_failed: bool,
    maintenance_error: Option<String>,
    checkpoint_error: Option<String>,
    catalog_error: Option<String>,
    storage_repair: Option<cold_restore::StorageRepair>,
    storage_fence: u64,
    storage_repair_deadline: Option<std::time::Instant>,
    storage_repair_timeout: bool,
    pending_orchestration_submissions: Vec<PendingOrchestrationSubmission>,
    pending_prompt_deliveries: Vec<PendingPromptDelivery>,
    pending_relay_activations: Vec<PendingRelayActivation>,
    /// Where the visible cursor was last broadcast to clients. A cursor-only
    /// change (no grid damage, e.g. a space typed over an already-blank cell,
    /// or a bare cursor move) must still emit a move; comparing against this
    /// keeps the clean-grid + unmoved-cursor case at zero bytes.
    last_cursor: Option<(u16, u16)>,
    last_cursor_visible: Option<bool>,
    /// The tokio half (Decision R1). Disk-touching agent work (connector
    /// toggles, PATH/settings probes) runs there; replies arrive through the
    /// [`AGENT_WAKER`] and are applied by [`Server::on_agent_reply`].
    agents: crate::runtime::AgentRuntime,
    pending_project_directories: HashMap<ProjectId, project_directory::DirectoryRequester>,
    // Clone subprocesses belong to the runtime. Keep only the initiating Project and requested name.
    pending_project_clones: HashMap<Token, (ProjectId, String)>,
    next_worktree_request: u64,
    pending_worktrees: HashMap<u64, PendingWorktree>,
    /// A dirty terminal projection arms one fixed checkpoint deadline. The
    /// deadline is not reset by later output, so continuous scrollback is
    /// checkpointed at a bounded cadence without a free-running timer.
    snapshot_deadline: Option<std::time::Instant>,
    checkpoint_pending: bool,
    checkpoint_in_flight: bool,
    last_checkpoint_ack: Option<u64>,
    /// Optional right-hand file tree. It owns no filesystem handles; all disk
    /// work and event watches live on the agent runtime.
    files: FileManager,
    /// Event-driven right-click menu targeting a Pane or file-tree row.
    context_menu: Option<ContextMenu>,
    notification: Option<AgentToast>,
    pending_notifications: HashMap<PaneId, PendingAgentNotification>,
    running: bool,
}

/// A pending/active mouse text selection: where the press landed and whether
/// a drag has started selecting yet.
#[derive(Clone, Copy)]
struct MouseSel {
    client: Token,
    pane: PaneId,
    press: (u16, u16),
    selecting: bool,
    /// The press was withheld from an app that owns the mouse: a release
    /// without a drag delivers it (with the release) as a plain click.
    deferred_press: bool,
}

impl Server {
    /// Bind the socket, spawn the first pane running `program args`, and lay it
    /// out. Returns the server and the `Poll` it runs on.
    pub fn bind(
        sock_path: &Path,
        program: &str,
        args: &[&str],
        cols: u16,
        rows: u16,
    ) -> std::io::Result<(Server, Poll)> {
        Self::bind_internal(sock_path, program, args, cols, rows, true)
    }

    fn bind_internal(
        sock_path: &Path,
        program: &str,
        args: &[&str],
        cols: u16,
        rows: u16,
        event_writes_enabled: bool,
    ) -> std::io::Result<(Server, Poll)> {
        let (mut server, poll) =
            Self::bind_for_recovery(sock_path, program, cols, rows, event_writes_enabled, false)?;
        server.bootstrap_default_project(poll.registry(), args)?;
        Ok((server, poll))
    }

    /// Bind a Workspace listener and runtime without spawning a throwaway
    /// initial shell, so recovery can restore straight into saved state.
    pub(super) fn bind_for_recovery(
        sock_path: &Path,
        program: &str,
        cols: u16,
        rows: u16,
        event_writes_enabled: bool,
        require_new: bool,
    ) -> std::io::Result<(Server, Poll)> {
        let name = sock_path
            .file_stem()
            .and_then(|value| value.to_str())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "Workspace socket needs a UTF-8 file stem",
                )
            })?;
        uniterm_proto::validate_workspace_name(name).map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid Workspace name '{name}': {error}"),
            )
        })?;
        prepare_socket_parent(sock_path)?;
        let workspace_lock = WorkspaceLock::acquire(sock_path)?;
        // Check under the same ownership lock held during restore and rename.
        // A stopped Workspace belongs to its owner just as a live one does.
        if require_new
            && (crate::workspace_catalog::exists(name)
                || crate::persist::exists(name)
                || crate::eventlog::exists(name))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("Workspace '{name}' already exists"),
            ));
        }
        if require_new {
            crate::privacy::verify_unused_name(name)?;
        }
        crate::privacy::verify(name)?;
        let listener = bind_workspace_listener(sock_path).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!(
                    "could not bind Workspace socket {}: {error}",
                    sock_path.display()
                ),
            )
        })?;
        let bound = BoundWorkspace {
            control_handoff: None,
            listener,
            identity: socket_identity(sock_path)?,
            claim: workspace_lock,
        };
        let (mut server, poll) = Self::from_bound_workspace(
            sock_path,
            name,
            program,
            (cols, rows),
            bound,
            event_writes_enabled,
        )?;
        // Discover host capability once, including when following is disabled.
        server.configure_theme_watcher();
        Ok((server, poll))
    }

    /// Create the initial single-Project, single-Pane Workspace when no
    /// durable snapshot or catalog definition is restored.
    pub(super) fn bootstrap_default_project(
        &mut self,
        reg: &Registry,
        args: &[&str],
    ) -> std::io::Result<()> {
        let root = std::env::current_dir()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let project_name = Path::new(&root)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("Default")
            .to_string();
        self.append_event(crate::eventlog::LogEvent::ProjectCreated {
            project: 1,
            name: project_name.clone(),
            root: root.clone(),
        });
        self.projects.push(Project {
            id: ProjectId(1),
            name: project_name,
            root: root.clone(),
            active_pane: None,
            metadata: HashMap::new(),
        });
        self.files.reset(ProjectId(1), root, false);
        let first = self.spawn_pane(reg, args).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("could not create the initial Pane: {error}"),
            )
        })?;
        self.windows.push(Win {
            stack_expanded: false,
            stack_parent: None,
            layout_scroll: 0,
            layout_mode: uniterm_core::layout::PaneLayout::default(),
            project: ProjectId(1),
            layout: LayoutNode::Leaf(first),
            active: first,
            zoomed: None,
            name: None,
        });
        self.projects[0].active_pane = Some(first);
        self.active_project = ProjectId(1);
        self.active_window = 0;
        self.relayout();
        Ok(())
    }

    // The normal bind path creates its first shell only after this succeeds.
    // An engine adopting a live listener must never execute that bootstrap.
    fn from_bound_workspace(
        sock_path: &Path,
        name: &str,
        program: &str,
        size: (u16, u16),
        bound: BoundWorkspace,
        event_writes_enabled: bool,
    ) -> std::io::Result<(Server, Poll)> {
        let (cols, rows) = size;
        let BoundWorkspace {
            control_handoff,
            mut listener,
            identity: bound_socket_identity,
            claim: workspace_lock,
        } = bound;

        let poll = Poll::new().map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("could not create core poller: {error}"),
            )
        })?;
        poll.registry()
            .register(&mut listener, LISTENER, Interest::READABLE)
            .map_err(|error| {
                std::io::Error::new(
                    error.kind(),
                    format!("could not register Workspace socket: {error}"),
                )
            })?;
        let waker = std::sync::Arc::new(mio::Waker::new(poll.registry(), AGENT_WAKER).map_err(
            |error| {
                std::io::Error::new(
                    error.kind(),
                    format!("could not register agent-runtime waker: {error}"),
                )
            },
        )?);
        let (control_handoff, writer) = control_handoff.unzip();
        let runtime = crate::runtime::spawn_agent_runtime_with_control(
            waker,
            sock_path.with_extension("control.sock"),
            control_handoff,
        );
        let agents = match runtime {
            Ok(agents) => agents,
            Err(error) => {
                if writer.is_none() {
                    let _ = remove_socket_if_unchanged(sock_path, bound_socket_identity);
                }
                return Err(error);
            }
        };

        let server = Server {
            accept_reserve: std::os::fd::AsFd::as_fd(&listener)
                .try_clone_to_owned()
                .ok(),
            listener,
            panes: HashMap::new(),
            process_names: HashMap::new(),
            recovery_panes: Vec::new(),
            cold_restore: cold_restore::ColdRestoreQueue::default(),
            accept_blocked_at: None,
            accept_after_storage: false,
            native_resumes: HashMap::new(),
            next_native_resume: 1,
            native_restore_requests: HashMap::new(),
            native_history_controls: std::collections::HashSet::new(),
            recovery_pending: Default::default(),
            editor_panes: HashMap::new(),
            pane_tokens: HashMap::new(),
            process_watches: HashMap::new(),
            pane_watches: HashMap::new(),
            windows: Vec::new(),
            active_window: 0,
            last_active_pane: None,
            projects: Vec::new(),
            active_project: ProjectId(1),
            next_project_id: 2,
            project_scroll: 0,
            sidebar_agent_scope: SidebarScope::Workspace,
            sidebar_server_scope: SidebarScope::Workspace,
            observatory_tab: ObservatoryTab::Agents,
            observatory_scroll: [0; 4],
            tab_scroll: 0,
            stack_scroll: 0,
            tab_scroll_follow_active: true,
            current_layout: Layout::default(),
            clients: HashMap::new(),
            cols: cols.max(1),
            rows: rows.max(1),
            next_token: FIRST_TOKEN,
            next_pane_id: 1,
            program: program.to_string(),
            agent_search_path: crate::workflow::search_path_from_env(),
            pending_launches: HashMap::new(),
            next_launch_request: 1,
            launch_resolution: None,
            last_broadcast_title: None,
            last_catalog_line: None,
            pending_catalog_line: None,
            pending_reads: Vec::new(),
            pending_pane_renders: Vec::new(),
            retiring_ptys: HashMap::new(),
            retiring_exits: HashMap::new(),
            sock_path: sock_path.to_path_buf(),
            socket_identity: bound_socket_identity,
            workspace_lock: Some(workspace_lock),
            pending_workspace_renames: HashMap::new(),
            preparing_workspace_rename: None,
            name: name.to_string(),
            hostname: system_hostname(),
            config: Config::default(),
            omarchy: theme_follow::State::default(),
            log: writer.unwrap_or_else(|| crate::eventlog::EventLog::open(name)),
            event_writes_enabled,
            tasks: uniterm_core::TaskList::new(),
            task_owners: HashMap::new(),
            task_evidence: HashMap::new(),
            task_detail_cache: None,
            tasks_dirty: false,
            waiting: uniterm_core::WaitingQueue::new(),
            auto_approval: uniterm_core::approval::AutoApproval::default(),
            pending_approval: HashMap::new(),
            delegated: HashMap::new(),
            delegation_opt_out: HashMap::new(),

            overwatch: Default::default(),
            overwatch_ui_dirty: false,
            overwatch_visibility_dirty: false,
            overwatch_focused: false,
            sidebar_label_reveals: HashMap::new(),
            overwatch_due: None,
            overwatch_check: false,
            overwatch_generation: 0,
            overwatch_model_requests: HashMap::new(),
            overwatch_model_catalog: None,
            overwatch_model_context: None,
            overwatch_start_deadline: None,
            overwatch_launch_pending: false,
            overwatch_restore_failed: false,
            instructions: uniterm_core::InstructionQueue::new(),
            run_graph: uniterm_core::RunGraph::new(),
            run_graph_sequence: 0,
            artifacts: uniterm_core::ArtifactLedger::new(),
            artifact_sequence: 0,
            pending_artifact_observations: HashSet::new(),
            dirty_artifact_observations: HashSet::new(),
            dev_servers: HashMap::new(),
            next_dev_server_sequence: 1,
            workspace_catalog_enabled: false,
            mouse_sel: None,
            divider_drag: None,
            sidebar_drag: None,
            scrollbar_drag: None,
            tab_drag: None,
            overview: None,
            today: None,
            today_landing: None,
            today_generation: 0,
            timeline_invocations: HashMap::new(),
            restored_invocations: HashMap::new(),
            state_protected: crate::privacy::is_protected(name),
            workflows: Vec::new(),
            relays: Vec::new(),
            orchestration_token_state: orchestration_token_seed(),
            durability_error: None,
            journal_failed: false,
            maintenance_error: None,
            checkpoint_error: None,
            catalog_error: None,
            storage_repair: None,
            storage_fence: 0,
            storage_repair_deadline: None,
            storage_repair_timeout: false,
            pending_orchestration_submissions: Vec::new(),
            pending_prompt_deliveries: Vec::new(),
            pending_relay_activations: Vec::new(),
            last_cursor: None,
            last_cursor_visible: None,
            agents,
            pending_project_directories: HashMap::new(),
            pending_project_clones: HashMap::new(),
            next_worktree_request: 1,
            pending_worktrees: HashMap::new(),
            snapshot_deadline: None,
            checkpoint_pending: false,
            checkpoint_in_flight: false,
            last_checkpoint_ack: None,
            files: FileManager::new(ProjectId(1), String::new()),
            context_menu: None,
            notification: None,
            pending_notifications: HashMap::new(),
            upgrade_requester: None,
            upgrade_reserve: Vec::new(),
            upgrade_candidate: None,
            running: true,
        };

        Ok((server, poll))
    }

    /// Run the event loop until no panes remain.
    pub fn run(&mut self, poll: &mut Poll) -> std::io::Result<()> {
        // Record the effective startup mode, including revocation when opted out.
        let enabled =
            self.config.persist_auto_approve && crate::eventlog::replay_auto_approval(self.name())?;
        self.append_event(crate::eventlog::LogEvent::AutoApprovalChanged { enabled });
        self.auto_approval.set_enabled(enabled);
        self.append_event(crate::eventlog::LogEvent::TimelineBoundary {
            reason: "Workspace started; earlier open invocations may have been interrupted".into(),
        });
        self.persist();
        // Native restore keeps childless placeholders until the runtime reply.
        // Its atomic binding is recorded after this boundary, inside run_loop.
        self.run_and_retire(poll)
    }

    /// Release PTYs before writing a failure diagnostic so their descriptors
    /// are available even when the server hit its process limit.
    fn run_and_retire(&mut self, poll: &mut Poll) -> std::io::Result<()> {
        let result = self.run_loop(poll);
        let panes = self.panes.len();
        let deferred = self.cold_restore.len();
        self.drain_clients_before_exit(poll);
        self.retire_all_ptys(poll);
        if let Err(error) = &result {
            self.record_exit_diagnostic("event_loop", error, panes, deferred);
        }
        result
    }

    fn record_exit_diagnostic(
        &self,
        stage: &str,
        error: &std::io::Error,
        panes: usize,
        deferred: usize,
    ) {
        let (failure, messages, bytes) = self.agents.backlog_diagnostic();
        // All strings here are internal labels. OS and provider error messages
        // can contain private paths or terminal text and never enter this file.
        let diagnostic = serde_json::json!({
            "stage": stage, "pid": std::process::id(),
            "time_unix_ms": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis(),
            "io_kind": format!("{:?}", error.kind()), "errno": error.raw_os_error(),
            "runtime_failure": failure, "queued_messages": messages, "queued_bytes": bytes,
            "event_cursor": self.log.current_sequence(), "last_acknowledged_checkpoint": self.last_checkpoint_ack,
            "panes": panes, "deferred_panes": deferred,
        });
        let _ = crate::persist::record_last_exit(self.name(), &diagnostic);
    }

    fn run_loop(&mut self, poll: &mut Poll) -> std::io::Result<()> {
        self.reserve_upgrade_capacity();
        self.agents.activate_prepared_runtime();
        let mut events = Events::with_capacity(256);
        let mut accepts_pending = false;
        let mut dead_clients = Vec::new();
        while self.running {
            self.agents.check_health()?;
            if accepts_pending {
                accepts_pending = self.on_accept(poll.registry());
            }
            self.service_pending_reads(poll.registry());
            // A stray signal interrupts epoll_wait (EINTR); retry, don't die.
            let (control_deadline, viewport_deadline) = self.client_deadlines(&mut dead_clients);
            if !dead_clients.is_empty() {
                for token in dead_clients.drain(..) {
                    // Preserve complete requests the peer sent before losing its
                    // output side. Removal can resize panes and arm new deadlines.
                    self.on_client(poll.registry(), token, true, false);
                }
                continue;
            }
            let cold_restore_ready = self.can_step_cold_restore();
            accepts_pending |= self.accept_after_storage && self.storage_repair.is_none();
            accepts_pending |= self
                .accept_blocked_at
                .is_some_and(|usage| self.descriptor_usage() < usage);
            let timeout = if accepts_pending
                || cold_restore_ready
                || (!self.pending_reads.is_empty() && !self.agents.backpressured())
            {
                // A real connection burst or bounded cold-restore batch remains
                // runnable. Poll without blocking so ready PTYs and clients get
                // priority first; once drained or backpressured, idle poll blocks.
                Some(std::time::Duration::ZERO)
            } else {
                self.next_detection_deadline()
                    .into_iter()
                    .chain(self.storage_repair_deadline)
                    .chain(control_deadline)
                    .chain(viewport_deadline)
                    .min()
                    .map(|deadline| deadline.saturating_duration_since(std::time::Instant::now()))
            };
            if let Err(e) = poll.poll(&mut events, timeout) {
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            for ev in events.iter() {
                let reg = poll.registry();
                let token = ev.token();
                if self.on_retiring_pty(reg, token) {
                    continue;
                } else if token == LISTENER {
                    accepts_pending |= self.on_accept(reg);
                } else if token == AGENT_WAKER {
                    for reply in self.agents.drain() {
                        self.on_agent_reply(reg, reply);
                    }
                } else if self.pane_tokens.contains_key(&token) {
                    self.on_pty(
                        reg,
                        token,
                        ev.is_readable() || ev.is_read_closed() || ev.is_error(),
                        ev.is_writable(),
                    );
                } else if self.process_watches.contains_key(&token) {
                    self.on_process_exit(reg, token);
                } else {
                    self.on_client(
                        reg,
                        token,
                        ev.is_readable() || ev.is_read_closed() || ev.is_error(),
                        ev.is_writable() || ev.is_write_closed(),
                    );
                }
            }
            if viewport_deadline.is_some_and(|due| due <= std::time::Instant::now()) {
                self.expire_blocked_viewports(poll.registry(), std::time::Instant::now());
            }
            self.expire_storage_repair();
            self.flush_detection_due(poll.registry());
            self.flush_approvals_due(poll.registry());
            self.flush_prompt_deliveries_due(poll.registry());
            self.flush_artifact_validations_due();
            self.flush_orchestration_elapsed_due(poll.registry());
            self.flush_orchestration_idle_due(poll.registry());
            self.flush_orchestration_stalls(poll.registry());
            self.retry_restored_panes(poll.registry());
            self.step_cold_restore(poll.registry());
            self.flush_overwatch_due(poll.registry());
            self.flush_overwatch_updates(poll.registry());
            self.flush_snapshot_due();
            self.flush_retiring_ptys(poll.registry());
            self.flush_task_updates(poll.registry());
            self.flush_today_animation(poll.registry());
            self.flush_sidebar_labels(poll.registry());
            self.flush_run_graph(poll.registry());
            self.flush_pane_renders_due(poll.registry(), std::time::Instant::now(), false);
            self.agents.check_health()?;
            if self.upgrade_candidate.is_some() {
                self.finish_server_upgrade(poll.registry());
            }
        }
        Ok(())
    }

    /// Deliver what each client is still owed once the loop has stopped: a
    /// repaint collapsed while its socket was backpressured, then the Exited
    /// notice, then the bytes themselves. Pending output used to die with the
    /// socket, so a client that was momentarily behind lost the last frame of
    /// a pane whose exit stopped the Workspace; on macOS, where a Unix socket
    /// buffers only a few KiB, that was the common case. The wait is bounded
    /// so a client that never reads cannot hold the stop open.
    fn drain_clients_before_exit(&mut self, poll: &mut Poll) {
        self.flush_pane_renders_due(poll.registry(), std::time::Instant::now(), true);
        let deadline = std::time::Instant::now() + CLIENT_DRAIN_BOUND;
        let mut events = Events::with_capacity(64);
        loop {
            let mut pending = false;
            let tokens: Vec<Token> = self.clients.keys().copied().collect();
            for token in tokens {
                let repaint = match self.clients.get_mut(&token) {
                    Some(client) if !client.dead => {
                        client.flush_ready();
                        if client.dead || client.wants_write() {
                            false
                        } else if let Some(frame) = client.final_frame.take() {
                            // The last picture of a pane that has closed is
                            // the last picture, full stop: nothing regenerated
                            // after it could show more.
                            client.repaint_pending = false;
                            client.renderer.invalidate();
                            client.queue_render(&frame);
                            client.flush_ready();
                            false
                        } else if client.repaint_pending {
                            client.repaint_pending = false;
                            true
                        } else {
                            if !client.exit_notified {
                                client.exit_notified = true;
                                client.queue(&encode_frame(&ServerMessage::Exited));
                                client.flush_ready();
                            }
                            false
                        }
                    }
                    _ => continue,
                };
                if repaint {
                    self.full_repaint_client(poll.registry(), token);
                }
                if let Some(client) = self.clients.get_mut(&token) {
                    if !client.dead {
                        pending |= client.wants_write() || !client.exit_notified;
                        let _ = set_interest(poll.registry(), client, token);
                    }
                }
            }
            if !pending {
                break;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                break;
            }
            let _ = poll.poll(&mut events, Some(deadline - now));
        }
    }

    fn next_detection_deadline(&self) -> Option<std::time::Instant> {
        self.panes
            .values()
            .flat_map(|pane| {
                pane.detection_candidate
                    .as_ref()
                    .map(|candidate| candidate.since + candidate.dwell)
                    .into_iter()
                    .chain(pane.metadata.values().filter_map(|value| value.expires))
                    .chain(pane.process_name_probe)
                    .chain(pane.pending_paste.as_ref().map(|pending| pending.deadline))
            })
            .chain(self.pending_approval.values().map(|pending| pending.due))
            .chain(self.notification.as_ref().map(|toast| toast.expires))
            .chain(
                self.pending_notifications
                    .values()
                    .map(|pending| pending.due),
            )
            .chain(next_orchestration_deadline(
                &self.pending_orchestration_submissions,
                &self.pending_prompt_deliveries,
                &self.workflows,
                &self.relays,
            ))
            .chain(self.today_animation_deadline())
            .chain(self.sidebar_label_deadline())
            .chain(self.pane_render_deadline())
            .chain(self.overwatch_due)
            .chain(self.upgrade_deadline())
            .chain(self.snapshot_deadline)
            .chain(self.next_reap_deadline())
            .min()
    }

    fn flush_detection_due(&mut self, reg: &Registry) {
        let now = std::time::Instant::now();
        let mut due = Vec::new();
        let mut process_due = Vec::new();
        let mut expired_pastes = Vec::new();
        for (&id, pane) in &self.panes {
            if pane
                .pending_paste
                .as_ref()
                .is_some_and(|pending| pending.deadline <= now)
            {
                expired_pastes.push(id);
            }
            if pane
                .detection_candidate
                .as_ref()
                .is_some_and(|candidate| now >= candidate.since + candidate.dwell)
            {
                due.push(id);
            }
            if pane
                .process_name_probe
                .is_some_and(|deadline| now >= deadline)
            {
                process_due.push(id);
            }
        }
        for id in expired_pastes {
            self.finish_paste(id, false);
        }
        let mut changed = false;
        // A shell submission can start a silent job after its echo. Observe
        // the foreground group once after that real input, never on a timer loop.
        for pane_id in process_due {
            let previous = self.automatic_pane_name(pane_id);
            let pane = self.panes.get_mut(&pane_id).unwrap();
            pane.process_name_probe = None;
            let foreground = pane.pty.foreground_process_group();
            if foreground != pane.foreground_pid || !self.process_names.contains_key(&pane_id) {
                pane.foreground_pid = foreground;
                self.process_names.remove(&pane_id);
                if let Some(pid) = foreground {
                    self.agents
                        .send(uniterm_proto::CoreToAgent::PaneProcessName { pane: pane_id, pid });
                }
            }
            changed |= previous != self.automatic_pane_name(pane_id);
        }
        let mut transitions = Vec::new();
        for pane_id in due {
            let candidate = self
                .panes
                .get_mut(&pane_id)
                .and_then(|pane| pane.detection_candidate.take());
            let Some(candidate) = candidate else {
                continue;
            };
            let Some(agent) = self
                .panes
                .get_mut(&pane_id)
                .and_then(|pane| pane.agent.as_mut())
            else {
                continue;
            };
            if !detection_candidate_can_apply(
                agent.status,
                agent.authority,
                candidate.status,
                candidate.authority,
            ) {
                continue;
            }
            if agent.status != candidate.status
                || agent.authority != candidate.authority
                || agent.evidence != candidate.evidence
                || !same_detection_provenance(&agent.provenance, &candidate.provenance)
            {
                let previous = agent.status;
                agent.status = candidate.status;
                agent.authority = candidate.authority;
                agent.evidence = candidate.evidence;
                agent.provenance = candidate.provenance;
                if previous != candidate.status {
                    self.append_event(crate::eventlog::LogEvent::AgentStatus {
                        pane: pane_id.0,
                        status: candidate.status,
                    });
                    transitions.push((pane_id, previous, candidate.status));
                }
                changed = true;
            } else {
                agent.provenance = candidate.provenance;
            }
        }
        for (pane, previous, status) in transitions {
            self.notify_agent_transition(pane, previous, status);
            self.maybe_auto_approve(reg, pane);
        }
        if changed {
            // A smoothed status detection changed a fleet pill; the layout is
            // unchanged, so refresh the rails in place instead of clearing the
            // screen. This is the dominant per-status-change path for a
            // screen-detected agent, so a full repaint here flickered the
            // sidebars on every working/idle flip.
            self.repaint_chrome_all(reg);
        }
        let mut metadata_changed = false;
        for (id, pane) in &mut self.panes {
            let before = pane.metadata.len();
            pane.metadata
                .retain(|_, value| value.expires.is_none_or(|expires| expires > now));
            if pane.metadata.len() != before {
                metadata_changed = true;
                if let Some(view) = self.today.as_mut() {
                    view.graph_agent_changed(*id);
                }
            }
        }
        if metadata_changed {
            // Expired agent metadata badges are chrome; update in place.
            self.repaint_chrome_all(reg);
            self.persist();
        }
        let due_notifications: Vec<PaneId> = self
            .pending_notifications
            .iter()
            .filter_map(|(pane, pending)| (pending.due <= now).then_some(*pane))
            .collect();
        for pane in due_notifications {
            let Some(pending) = self.pending_notifications.remove(&pane) else {
                continue;
            };
            let still_current = self
                .panes
                .get(&pane)
                .and_then(|pane| pane.agent.as_ref())
                .is_some_and(|agent| agent.status == pending.status);
            if still_current {
                self.deliver_agent_notification(reg, pane, pending.previous, pending.status);
            }
        }
        if self
            .notification
            .as_ref()
            .is_some_and(|toast| toast.expires <= now)
        {
            self.notification = None;
            self.full_repaint_all(reg);
        }
        self.service_pending_waits(reg);
    }

    // --- pane lifecycle ----------------------------------------------------

    fn spawn_pane(&mut self, reg: &Registry, args: &[&str]) -> std::io::Result<PaneId> {
        let cwd = self
            .projects
            .iter()
            .find(|project| project.id == self.active_project)
            .map(|project| PathBuf::from(&project.root));
        self.spawn_pane_at(reg, args, cwd.as_deref())
    }

    fn spawn_pane_at(
        &mut self,
        reg: &Registry,
        args: &[&str],
        cwd: Option<&Path>,
    ) -> std::io::Result<PaneId> {
        self.spawn_pane_at_size(reg, args, cwd, Rect::new(0, 0, self.cols, self.rows))
    }

    /// Set the PTY size before exec so embedded terminals never see a false viewport.
    fn spawn_pane_at_size(
        &mut self,
        reg: &Registry,
        args: &[&str],
        cwd: Option<&Path>,
        size: Rect,
    ) -> std::io::Result<PaneId> {
        let id = PaneId(self.next_pane_id);
        self.next_pane_id += 1;
        self.spawn_pane_with_id_at_size(reg, id, args, cwd, size)?;
        Ok(id)
    }

    fn spawn_pane_with_id_at_size(
        &mut self,
        reg: &Registry,
        id: PaneId,
        args: &[&str],
        cwd: Option<&Path>,
        size: Rect,
    ) -> std::io::Result<()> {
        self.spawn_pane_with_id_at_size_inner(reg, id, args, cwd, size, true)
    }

    fn spawn_pane_with_id_at_size_quiet(
        &mut self,
        reg: &Registry,
        id: PaneId,
        args: &[&str],
        cwd: Option<&Path>,
        size: Rect,
    ) -> std::io::Result<()> {
        // Every restore spawn passes here. Refuse before allocating when the
        // descriptor budget is spent, so clients, the runtime and persistence
        // keep their headroom; the caller retains the Pane without a PTY.
        // Background work is gated on its larger reserve before it gets here,
        // so a refusal at this point is a Pane someone asked for: try to grow
        // the soft limit first.
        if !self.ensure_interactive_headroom() {
            self.cold_restore.note_capacity_blocked(id);
            return Err(self.descriptor_shortage());
        }
        let result = self.spawn_pane_with_id_at_size_inner(reg, id, args, cwd, size, false);
        self.note_restore_spawn(id, &result);
        result
    }

    fn spawn_pane_with_id_at_size_inner(
        &mut self,
        reg: &Registry,
        id: PaneId,
        args: &[&str],
        cwd: Option<&Path>,
        size: Rect,
        emit_events: bool,
    ) -> std::io::Result<()> {
        let sock = self.sock_path.to_string_lossy().into_owned();
        let pane_id_text = id.0.to_string();
        let hook_bin = hook_binary();
        let pty = PtyProcess::spawn(
            &self.program,
            args,
            size.w,
            size.h,
            cwd,
            &[
                ("UNITERM_SOCKET", sock.as_str()),
                ("UNITERM_PANE_ID", pane_id_text.as_str()),
                ("UNITERM_BIN", hook_bin),
                ("UNITERM", "1"),
                ("UNITERM_INBOX", "ut inbox discover; ut --skill monitoring"),
                // A new Pane must never inherit its launcher's bearer identity.
                ("UNITERM_INBOX_IDENTITY", ""),
            ],
        )
        .map_err(|error| {
            if cold_restore::is_descriptor_shortage(&error) {
                error
            } else {
                std::io::Error::new(error.kind(), format!("PTY process spawn failed: {error}"))
            }
        })?;
        self.insert_pane_at_size(reg, id, args, cwd, pty, size)?;
        if emit_events {
            self.append_event(crate::eventlog::LogEvent::PaneLaunchProfile {
                pane: id.0,
                args: args.iter().map(|value| (*value).to_string()).collect(),
            });
            self.append_event(crate::eventlog::LogEvent::PaneSpawned { pane: id.0 });
        }

        Ok(())
    }

    fn insert_pane_at_size(
        &mut self,
        reg: &Registry,
        id: PaneId,
        args: &[&str],
        cwd: Option<&Path>,
        pty: PtyProcess,
        size: Rect,
    ) -> std::io::Result<()> {
        let mut term = Terminal::new(size.w.max(1), size.h.max(1));
        term.set_scrollback_limit(self.config.scrollback_limit);
        term.set_default_colors(self.config.theme.foreground, self.config.theme.background);

        let state = PaneState {
            last_input_minute: None,
            output_render: Default::default(),
            cwd: cwd.map(Path::to_path_buf),
            copy: None,
            agent: None,
            foreground_pid: None,
            auto_name_enabled: self.config.auto_tab_names,
            process_name_probe: None,
            last_evidence_hash: 0,
            last_dev_server_evidence_hash: 0,
            dev_discovery_pending: false,
            dev_discovery_dirty: false,
            detection_candidate: None,
            last_detection: None,
            metadata: HashMap::new(),
            input: Vec::new(),
            input_offset: 0,
            pending_paste: None,
            launch_args: args.iter().map(|value| (*value).to_string()).collect(),
            editor_file: None,
        };
        self.register_pane(reg, id, pty, term, state)?;
        Ok(())
    }

    /// Install a zero-descriptor deferred placeholder for cold restore.
    /// Emits no events and schedules no runtime or PTY discovery work.
    fn insert_deferred_pane(
        &mut self,
        id: PaneId,
        launch_args: Vec<String>,
        cwd: Option<PathBuf>,
        metadata: HashMap<String, MetadataValue>,
    ) {
        let token = Token(self.next_token);
        self.next_token += 1;
        // The deferred PTY remembers the geometry for its eventual spawn.
        // Only visible placeholders need a viewport before materialization.
        let mut term = Terminal::new(1, 1);
        term.set_scrollback_limit(self.config.scrollback_limit);
        term.set_default_colors(self.config.theme.foreground, self.config.theme.background);
        let pty = PtyProcess::deferred(self.cols.max(1), self.rows.max(1));
        let state = PaneState {
            last_input_minute: None,
            output_render: Default::default(),
            cwd,
            copy: None,
            agent: None,
            foreground_pid: None,
            auto_name_enabled: self.config.auto_tab_names,
            process_name_probe: None,
            last_evidence_hash: 0,
            last_dev_server_evidence_hash: 0,
            dev_discovery_pending: false,
            dev_discovery_dirty: false,
            detection_candidate: None,
            last_detection: None,
            metadata,
            input: Vec::new(),
            input_offset: 0,
            pending_paste: None,
            launch_args,
            editor_file: None,
        };
        self.panes.insert(
            id,
            Pane {
                recovery: None,
                pty,
                term,
                token,
                state,
            },
        );
    }

    pub(super) fn deregister_pty(reg: &Registry, pty: &PtyProcess) {
        if let Some(fd) = pty.registered_fd() {
            let _ = reg.deregister(&mut SourceFd(&fd));
        }
    }

    // Registration is side-effect free for a candidate. An inherited partial
    // write must get a writable edge even if the client never types again.
    fn register_pane(
        &mut self,
        reg: &Registry,
        id: PaneId,
        pty: PtyProcess,
        term: Terminal,
        state: PaneState,
    ) -> std::io::Result<()> {
        let token = Token(self.next_token);
        self.next_token += 1;
        let registered_fd = pty.registered_fd();
        if let Some(fd) = registered_fd {
            pty.set_nonblocking().map_err(|error| {
                std::io::Error::new(
                    error.kind(),
                    format!("PTY nonblocking setup failed: {error}"),
                )
            })?;
            let interest = if state.input_offset < state.input.len() {
                Interest::READABLE | Interest::WRITABLE
            } else {
                Interest::READABLE
            };
            if let Err(error) = reg.register(&mut SourceFd(&fd), token, interest) {
                // A spawned child remains ours even when epoll/kqueue has no room
                // for its descriptor. Hand it to the normal reaper before failing.
                if !self.agents.awaiting_handoff() {
                    self.retire_pty(reg, pty);
                }
                return Err(std::io::Error::new(
                    error.kind(),
                    format!("PTY readiness registration failed: {error}"),
                ));
            }
        }
        self.panes.insert(
            id,
            Pane {
                recovery: None,
                pty,
                term,
                token,
                state,
            },
        );
        if registered_fd.is_some() {
            self.pane_tokens.insert(token, id);
        }
        Ok(())
    }

    fn settings_snapshot(&self) -> uniterm_proto::SettingsSnapshot {
        uniterm_proto::SettingsSnapshot {
            inbox_retention: self.config.inbox_retention,
            omarchy_available: self.omarchy.available,
            follow_omarchy_theme: self.config.follow_omarchy_theme,
            effective_theme: self.config.theme,
            theme_follow_error: self.omarchy.error.clone(),
            theme: self.config.theme_preset.name().to_string(),
            themes: uniterm_core::ThemePreset::ALL
                .iter()
                .map(|preset| preset.name().to_string())
                .collect(),
            status: self.config.status,
            status_top: self.config.status_position == StatusPosition::Top,
            tab_label_alignment: self.config.tab_label_alignment.name().into(),
            tab_widths: Some(uniterm_proto::TabWidths {
                tabs: self.config.tab_min_width,
                sub_tabs: self.config.sub_tab_min_width,
            }),
            combined_projects: Some(self.config.combined_projects),
            can_move_tabs_between_projects: true,
            can_clone_project: true,
            run_graph: self.config.run_graph,
            sidebar: self.config.sidebar,
            sidebar_width: self.config.sidebar_width,
            file_sidebar: self.config.file_sidebar,
            file_sidebar_width: self.config.file_sidebar_width,
            notification_delivery: self.config.notifications.name().to_string(),
            notification_deliveries: uniterm_core::NotificationDelivery::ALL
                .iter()
                .map(|delivery| delivery.name().to_string())
                .collect(),
            notify_completion: self.config.notify_completion,
            notification_sound: self.config.notification_sound.name().to_string(),
            notification_sounds: uniterm_core::NotificationSound::ALL
                .iter()
                .map(|sound| sound.name().to_string())
                .collect(),
            notification_sound_file: self.config.notification_sound_file.clone(),
            focus_follows_mouse: self.config.focus_follows_mouse,
            freeze_on_select: self.config.freeze_on_select,
            copy_on_select: self.config.copy_on_select,
            confirm_close: self.config.confirm_close,
            confirm_tab_close: self.config.confirm_tab_close,
            scrollback_limit: self.config.scrollback_limit,
            restore: self.config.restore,
            auto_update_connectors: self.config.auto_update_connectors,
            auto_install_connectors: self.config.auto_install_connectors,
            persist_auto_approve: self.config.persist_auto_approve,
            auto_trust_projects: self.config.auto_trust_projects,
            auto_tab_names: self.config.auto_tab_names,
            auto_track_tasks: self.config.auto_track_tasks,
            switcher_enabled: self.config.switcher_enabled,
            guardrail_max_active_runs: self.config.guardrails.max_active_runs,
            guardrail_max_role_panes: self.config.guardrails.max_role_panes,
            guardrail_max_iterations: self.config.guardrails.max_iterations,
            guardrail_max_elapsed_minutes: self.config.guardrails.max_elapsed_seconds / 60,
            guardrail_allowed_projects: self.config.guardrail_allowed_projects_text(),
            editor: self.config.editor.clone(),
            editor_rules: self.config.editor_rules_text(),
        }
    }

    fn sync_file_manager(&mut self, focus: bool) {
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.id == self.active_project)
        else {
            return;
        };
        if self.files.project != project.id || self.files.root != project.root {
            if !self.files.root.is_empty() {
                self.agents.send(uniterm_proto::CoreToAgent::FileWatchSet {
                    project: self.files.project,
                    root: self.files.root.clone(),
                    directories: Vec::new(),
                });
                self.agents
                    .send(uniterm_proto::CoreToAgent::GitChangeWatchSet {
                        project: self.files.project,
                        root: None,
                    });
            }
            self.files.reset(project.id, project.root.clone(), focus);
        } else if focus {
            self.files.focused = true;
        }
        let root = self.files.root.clone();
        self.request_file_listing(root);
        self.sync_file_watches();
        self.sync_git_change_watch();
    }

    /// Start file work only when a client can see the File manager, and tear
    /// it down when geometry or attachment state makes that view inactive.
    fn reconcile_file_manager_runtime(&mut self, was_visible: bool, had_clients: bool) {
        let has_clients = self
            .clients
            .values()
            .any(|client| client.attached && !client.dead);
        let visible = self.file_manager_visible();
        if visible && has_clients {
            if !was_visible || !had_clients {
                self.sync_file_manager(false);
            }
        } else {
            self.files.focused = false;
            self.stop_file_watches();
        }
    }

    fn request_file_listing(&mut self, directory: String) {
        if !self.file_manager_visible()
            || !self
                .clients
                .values()
                .any(|client| client.attached && !client.dead)
            || !self.files.request(&directory)
        {
            return;
        }
        self.agents.send(uniterm_proto::CoreToAgent::FileList {
            project: self.files.project,
            root: self.files.root.clone(),
            directory,
        });
    }

    fn sync_file_watches(&self) {
        if !self.file_manager_visible()
            || !self
                .clients
                .values()
                .any(|client| client.attached && !client.dead)
        {
            return;
        }
        self.agents.send(uniterm_proto::CoreToAgent::FileWatchSet {
            project: self.files.project,
            root: self.files.root.clone(),
            directories: self.files.watched_directories(),
        });
    }

    fn sync_git_change_watch(&self) {
        if !self.file_manager_visible()
            || !self
                .clients
                .values()
                .any(|client| client.attached && !client.dead)
        {
            return;
        }
        self.agents
            .send(uniterm_proto::CoreToAgent::GitChangeWatchSet {
                project: self.files.project,
                root: Some(self.files.root.clone()),
            });
    }

    fn stop_file_watches(&self) {
        self.agents.send(uniterm_proto::CoreToAgent::FileWatchSet {
            project: self.files.project,
            root: self.files.root.clone(),
            directories: Vec::new(),
        });
        self.agents
            .send(uniterm_proto::CoreToAgent::GitChangeWatchSet {
                project: self.files.project,
                root: None,
            });
    }

    fn handle_file_action(&mut self, reg: &Registry, action: FileAction) {
        match action {
            FileAction::None => return,
            FileAction::Redraw | FileAction::Blur => self.full_repaint_all(reg),
            FileAction::Refresh(directories) => {
                for directory in directories {
                    self.request_file_listing(directory);
                }
                self.sync_file_watches();
                self.full_repaint_all(reg);
            }
            FileAction::Mutate(operation) => {
                self.agents.send(uniterm_proto::CoreToAgent::FileMutate {
                    project: self.files.project,
                    root: self.files.root.clone(),
                    operation,
                });
                self.full_repaint_all(reg);
            }
            FileAction::OpenFileManager(directory) => {
                self.files.error = None;
                self.agents
                    .send(uniterm_proto::CoreToAgent::FileManagerOpen {
                        project: self.files.project,
                        root: self.files.root.clone(),
                        directory,
                    });
                self.full_repaint_all(reg);
            }
            FileAction::Open(path) => {
                let command = self.config.editor_for_path(&path).to_string();
                self.files.error = None;
                self.agents.send(uniterm_proto::CoreToAgent::EditorOpen {
                    project: self.files.project,
                    path,
                    command,
                });
                self.full_repaint_all(reg);
            }
            FileAction::Copy(path) => {
                self.send_raw_ops(reg, &crate::copymode::osc52(&path));
                self.full_repaint_all(reg);
            }
        }
        self.sync_file_watches();
    }

    fn open_context_menu(&mut self, reg: &Registry, cx: u16, cy: u16) {
        let file_sidebar = self.observatory_width();
        let target = if self.observatory_tab == ObservatoryTab::Agents
            && file_sidebar > 0
            && cx >= self.cols.saturating_sub(file_sidebar)
        {
            self.agent_context_target(cy)
        } else if self.observatory_tab == ObservatoryTab::WebServers
            && file_sidebar > 0
            && cx >= self.cols.saturating_sub(file_sidebar)
        {
            self.dev_server_context_target(cy)
        } else if self.file_manager_visible()
            && file_sidebar > 0
            && cx >= self.cols.saturating_sub(file_sidebar)
        {
            self.files.focused = true;
            let area = self.sidebar_area();
            let rows = self.file_sidebar_rows(area);
            let row = if let Some(slot) = rows.slot_at(cy) {
                let capacity = rows.capacity();
                let first = self.files.first_visible(capacity);
                self.files.select_at(slot, first, capacity)
            } else {
                None
            };
            Some(match row {
                Some(row) => ContextTarget::File {
                    path: row.path,
                    name: row.name,
                    is_dir: row.is_dir,
                    expanded: row.expanded,
                },
                None => ContextTarget::FileRoot {
                    path: self.files.root.clone(),
                    show_hidden: self.files.show_hidden,
                },
            })
        } else {
            self.current_layout
                .panes
                .iter()
                .find(|(_, rect)| rect.contains(cx, cy))
                .map(|(pane, _)| ContextTarget::Pane(*pane))
        };

        if matches!(target, Some(ContextTarget::Pane(_))) {
            self.files.focused = false;
        }
        self.mouse_sel = None;
        self.context_menu = target.map(|target| match target {
            ContextTarget::Pane(pane) => ContextMenu::pane(
                pane,
                cx,
                cy,
                self.pane_move_destinations(pane),
                self.windows[self.active_window].layout_mode,
            ),
            other => ContextMenu::new(other, cx, cy),
        });
        self.full_repaint_all(reg);
    }

    fn handle_context_mouse(
        &mut self,
        reg: &Registry,
        client: Token,
        cx: u16,
        cy: u16,
        kind: MouseKind,
    ) {
        match kind {
            MouseKind::Hover => {
                if self
                    .context_menu
                    .as_mut()
                    .is_some_and(|menu| menu.hover(self.cols, self.rows, cx, cy))
                {
                    self.full_repaint_all(reg);
                }
            }
            MouseKind::Click | MouseKind::Release => {
                let (cols, rows) = (self.cols, self.rows);
                let result = self
                    .context_menu
                    .as_mut()
                    .map(|menu| menu.click(cols, rows, cx, cy));
                if let Some(result) = result {
                    self.apply_context_input(reg, client, result);
                }
            }
            MouseKind::WheelUp | MouseKind::WheelDown => {
                // A wheel step at the end of a scrolled list changes nothing
                // and must not repaint.
                if self.context_menu.as_mut().is_some_and(|menu| {
                    menu.wheel(self.cols, self.rows, kind == MouseKind::WheelUp)
                }) {
                    self.full_repaint_all(reg);
                }
            }
            MouseKind::RightClick
            | MouseKind::Drag
            | MouseKind::WheelLeft
            | MouseKind::WheelRight => {}
        }
    }

    fn handle_context_input(&mut self, reg: &Registry, client: Token, input: &[u8]) {
        let (cols, rows) = (self.cols, self.rows);
        let result = self
            .context_menu
            .as_mut()
            .map(|menu| menu.handle(cols, rows, input))
            .unwrap_or(ContextInput::None);
        self.apply_context_input(reg, client, result);
    }

    /// Keyboard and pointer input reach the menu through different entry
    /// points but end here, so navigating, dismissing, and running an item
    /// mean the same thing for both.
    fn apply_context_input(&mut self, reg: &Registry, client: Token, result: ContextInput) {
        match result {
            ContextInput::None => {}
            ContextInput::Redraw => self.full_repaint_all(reg),
            ContextInput::Close => {
                self.context_menu = None;
                self.full_repaint_all(reg);
            }
            ContextInput::Run(action) => {
                if let Some(menu) = self.context_menu.take() {
                    self.run_context_action(reg, client, menu, action);
                }
            }
        }
    }

    fn run_context_action(
        &mut self,
        reg: &Registry,
        client: Token,
        menu: ContextMenu,
        action: ContextAction,
    ) {
        match action {
            ContextAction::FocusAgent | ContextAction::CopyAgentPath | ContextAction::StopAgent => {
                self.run_agent_context_action(reg, client, menu.target, action);
                self.full_repaint_all(reg);
            }
            ContextAction::OpenServer
            | ContextAction::CopyServerAddress
            | ContextAction::FocusServer
            | ContextAction::StopServer => {
                self.full_repaint_all(reg);
                self.run_dev_server_action(reg, client, menu.target, action);
            }
            ContextAction::PaneLayout(mode) => {
                if let ContextTarget::Pane(pane) = menu.target {
                    self.set_pane_layout(reg, pane, mode);
                }
                self.full_repaint_all(reg);
            }
            ContextAction::SplitRight | ContextAction::SplitDown => {
                let ContextTarget::Pane(pane) = menu.target else {
                    self.full_repaint_all(reg);
                    return;
                };
                if self.focus_context_pane(pane) {
                    let axis = if action == ContextAction::SplitRight {
                        SplitAxis::LeftRight
                    } else {
                        SplitAxis::TopBottom
                    };
                    self.handle_command(reg, Command::Split(axis));
                } else {
                    self.full_repaint_all(reg);
                }
            }
            ContextAction::Zoom => {
                let ContextTarget::Pane(pane) = menu.target else {
                    self.full_repaint_all(reg);
                    return;
                };
                if self.focus_context_pane(pane) {
                    self.handle_command(reg, Command::ZoomToggle);
                } else {
                    self.full_repaint_all(reg);
                }
            }
            ContextAction::Overview => {
                let ContextTarget::Pane(pane) = menu.target else {
                    self.full_repaint_all(reg);
                    return;
                };
                if self.focus_context_pane(pane) {
                    self.handle_command(reg, Command::Overview);
                } else {
                    self.full_repaint_all(reg);
                }
            }
            ContextAction::CopyMode => {
                let ContextTarget::Pane(pane) = menu.target else {
                    self.full_repaint_all(reg);
                    return;
                };
                if self.focus_context_pane(pane) {
                    self.handle_command(reg, Command::CopyMode);
                } else {
                    self.full_repaint_all(reg);
                }
            }
            ContextAction::NewTab => self.handle_command(reg, Command::NewWindow),
            ContextAction::MoveToTab(target) => {
                let ContextTarget::Pane(pane) = menu.target else {
                    self.full_repaint_all(reg);
                    return;
                };
                // The index was resolved when the menu opened; a Tab that
                // closed since would make it name a different Tab.
                let moved = self
                    .resolve_move_target(target, menu.anchor_for(action))
                    .is_some_and(|target| self.move_pane_to_window(reg, pane, target));
                if !moved {
                    self.full_repaint_all(reg);
                }
            }
            ContextAction::MoveToNewTab => {
                let ContextTarget::Pane(pane) = menu.target else {
                    self.full_repaint_all(reg);
                    return;
                };
                if !self.move_pane_to_new_window(reg, pane) {
                    self.full_repaint_all(reg);
                }
            }
            ContextAction::ClosePane => {
                let ContextTarget::Pane(pane) = menu.target else {
                    self.full_repaint_all(reg);
                    return;
                };
                self.close_pane(reg, pane);
            }
            // The two navigation actions are consumed inside the menu; like
            // Cancel, reaching here with one only clears the menu.
            ContextAction::Cancel | ContextAction::OpenMoveSubmenu | ContextAction::Back => {
                self.full_repaint_all(reg)
            }
            ContextAction::Open
            | ContextAction::OpenFileManager
            | ContextAction::CopyPath
            | ContextAction::CopyRelativePath
            | ContextAction::NewFile
            | ContextAction::NewFolder
            | ContextAction::Rename
            | ContextAction::Delete
            | ContextAction::ConfirmFileDelete
            | ContextAction::Refresh
            | ContextAction::ToggleHidden => self.run_file_context_action(reg, menu, action),
        }
    }

    fn run_file_context_action(
        &mut self,
        reg: &Registry,
        menu: ContextMenu,
        action: ContextAction,
    ) {
        let (path, is_dir, name, is_root) = match &menu.target {
            ContextTarget::File {
                path, name, is_dir, ..
            } => (path.clone(), *is_dir, Some(name.clone()), false),
            ContextTarget::FileRoot { path, .. } => (path.clone(), true, None, true),
            ContextTarget::ConfirmFileDelete { path, is_dir } => {
                (path.clone(), *is_dir, None, false)
            }
            _ => {
                self.full_repaint_all(reg);
                return;
            }
        };
        let file_action = match action {
            ContextAction::Open if !is_root => self.files.open_path(&path, is_dir),
            ContextAction::CopyPath => FileAction::Copy(path),
            ContextAction::CopyRelativePath => FileAction::Copy(self.files.relative_path(&path)),
            ContextAction::NewFile => self.files.begin_create(&path, is_dir, false),
            ContextAction::NewFolder => self.files.begin_create(&path, is_dir, true),
            ContextAction::Rename if !is_root => self
                .files
                .begin_rename(&path, name.as_deref().unwrap_or("")),
            ContextAction::Delete if !is_root => {
                self.context_menu = Some(ContextMenu::new(
                    ContextTarget::ConfirmFileDelete { path, is_dir },
                    menu.x,
                    menu.y,
                ));
                self.full_repaint_all(reg);
                return;
            }
            ContextAction::ConfirmFileDelete => {
                FileAction::Mutate(uniterm_proto::FileOperation::Delete { path })
            }
            ContextAction::Refresh | ContextAction::OpenFileManager => {
                let directory = if is_dir {
                    path
                } else {
                    Path::new(&path)
                        .parent()
                        .unwrap_or_else(|| Path::new(&self.files.root))
                        .to_string_lossy()
                        .into_owned()
                };
                if action == ContextAction::OpenFileManager {
                    FileAction::OpenFileManager(directory)
                } else {
                    FileAction::Refresh(vec![directory])
                }
            }
            ContextAction::ToggleHidden if is_root => self.files.toggle_hidden(),
            _ => FileAction::Redraw,
        };
        self.handle_file_action(reg, file_action);
    }

    /// Return keyboard ownership to the terminal without closing Files.
    /// Callers repaint chrome only when ownership actually changes.
    fn focus_terminal_input(&mut self) -> bool {
        let overwatch = std::mem::take(&mut self.overwatch_focused);
        std::mem::take(&mut self.files.focused) || overwatch
    }

    fn focus_context_pane(&mut self, pane: PaneId) -> bool {
        let window = &mut self.windows[self.active_window];
        if !window.layout.contains_pane(pane) {
            return false;
        }
        if window.active != pane {
            self.last_active_pane = Some(window.active);
            window.active = pane;
        }
        true
    }

    /// Focus a stable Pane id across Project and Tab boundaries.
    fn focus_pane_target(&mut self, reg: &Registry, pane: PaneId) -> bool {
        if self.overwatch.pane == Some(pane) && self.is_overwatch_pane(pane) {
            self.focus_overwatch(reg);
            return true;
        }
        let Some(window) = self
            .windows
            .iter()
            .position(|tab| tab.layout.contains_pane(pane))
        else {
            return false;
        };
        let project = self.windows[window].project;
        self.close_today();
        if project != self.active_project {
            self.append_event(crate::eventlog::LogEvent::ProjectSelected { project: project.0 });
        }
        let was_zoomed = self.windows[window].zoomed.is_some();
        let previous = self.windows[self.active_window].active;
        self.windows[window].active = pane;
        if was_zoomed {
            self.windows[window].zoomed = Some(pane);
        }
        self.activate_window(reg, window);
        if previous != pane {
            self.last_active_pane = Some(previous);
        }
        self.promote_pane_now(reg, pane);
        if let Some(project) = self.projects.iter_mut().find(|item| item.id == project) {
            project.active_pane = Some(pane);
        }
        self.focus_terminal_input();
        self.overview = None;
        self.context_menu = None;
        self.relayout();
        self.full_repaint_all(reg);
        self.persist();
        true
    }

    /// Focus a 1-based Tab and optional Pane ordinal within one Project.
    ///
    /// Ordinals are resolved against one server-owned hierarchy snapshot so
    /// automation never races a client-side list lookup against a later focus.
    /// Omitting `pane` preserves the Tab's remembered active Pane.
    fn focus_hierarchy_target(
        &mut self,
        reg: &Registry,
        project: ProjectId,
        tab: u32,
        pane: Option<u32>,
    ) -> Option<PaneId> {
        let tab_index = usize::try_from(tab.checked_sub(1)?).ok()?;
        let window = *self.project_window_indices(project).get(tab_index)?;
        let target = match pane {
            Some(pane) => {
                let pane_index = usize::try_from(pane.checked_sub(1)?).ok()?;
                *self.windows[window].layout.pane_ids().get(pane_index)?
            }
            None => self.windows[window].active,
        };
        self.focus_pane_target(reg, target).then_some(target)
    }

    fn apply_tab_widths(&mut self, widths: uniterm_proto::TabWidthPatch) -> bool {
        let tabs = widths.tabs.unwrap_or(self.config.tab_min_width);
        let sub_tabs = widths.sub_tabs.unwrap_or(self.config.sub_tab_min_width);
        let root_changed = tabs != self.config.tab_min_width;
        let stack_changed = sub_tabs != self.config.sub_tab_min_width;
        if !root_changed && !stack_changed {
            return false;
        }
        self.config.tab_min_width = tabs;
        self.config.sub_tab_min_width = sub_tabs;
        if self.today.is_some() || !self.config.status {
            // Wait until both strips have real geometry again.
            self.tab_scroll_follow_active = true;
        } else {
            if root_changed {
                self.tab_scroll = self.tab_bar_layout(true).scroll;
            }
            if stack_changed {
                self.stack_scroll = self.stack_tab_layout(true).scroll;
            }
        }
        true
    }

    fn reply_settings(&mut self, reg: &Registry, token: Token, saved: bool, error: Option<String>) {
        let frame = self.settings_snapshot().encode_reply(saved, error);
        if let Some(client) = self.clients.get_mut(&token) {
            client.queue(&frame);
            client.flush();
            let _ = set_interest(reg, client, token);
        }
    }

    fn set_pane_metadata(
        &mut self,
        reg: &Registry,
        pane: PaneId,
        key: &str,
        value: &str,
        ttl_seconds: Option<u64>,
    ) {
        let key = sanitize_metadata_key(key);
        let value: String = value.trim().chars().take(200).collect();
        if key.is_empty() || !self.panes.contains_key(&pane) {
            return;
        }
        self.append_event(crate::eventlog::LogEvent::PaneMetadataSet {
            pane: pane.0,
            key: key.clone(),
            value: value.clone(),
            observation: None,
        });
        let pane_state = self.panes.get_mut(&pane).unwrap();
        if value.is_empty() {
            pane_state.metadata.remove(&key);
        } else {
            pane_state.metadata.insert(
                key,
                MetadataValue {
                    value,
                    expires: ttl_seconds.map(|seconds| {
                        std::time::Instant::now()
                            + std::time::Duration::from_secs(seconds.clamp(1, 86_400))
                    }),
                },
            );
        }
        if let Some(view) = self.today.as_mut() {
            view.graph_agent_changed(pane);
        }
        self.full_repaint_all(reg);
        self.persist();
    }

    fn set_project_metadata(&mut self, reg: &Registry, project: ProjectId, key: &str, value: &str) {
        let key = sanitize_metadata_key(key);
        let value: String = value.trim().chars().take(200).collect();
        let Some(index) = self.projects.iter().position(|item| item.id == project) else {
            return;
        };
        if key.is_empty() || worktree::reserved_metadata(&key) {
            return;
        }
        self.append_event(crate::eventlog::LogEvent::ProjectMetadataSet {
            project: project.0,
            key: key.clone(),
            value: value.clone(),
        });
        if value.is_empty() {
            self.projects[index].metadata.remove(&key);
        } else {
            self.projects[index].metadata.insert(key, value);
        }
        self.full_repaint_all(reg);
        self.persist();
    }

    fn apply_settings(
        &mut self,
        reg: &Registry,
        token: Token,
        mut patch: uniterm_proto::SettingsPatch,
    ) {
        if let Some(enabled) = patch.follow_omarchy_theme {
            if !self.omarchy.available {
                self.reply_settings(
                    reg,
                    token,
                    false,
                    Some("Theme following is available only on Omarchy hosts".into()),
                );
                return;
            }
            if patch
                == (uniterm_proto::SettingsPatch {
                    follow_omarchy_theme: Some(enabled),
                    ..Default::default()
                })
            {
                if self.config.follow_omarchy_theme == enabled {
                    self.reply_settings(reg, token, true, None);
                } else {
                    self.set_theme_following(reg, enabled);
                    self.agents.send(uniterm_proto::CoreToAgent::ConfigSave {
                        client: token.0 as u64,
                        text: self.config.to_text(),
                    });
                }
                return;
            }
            if patch.editor.is_some() || patch.editor_rules.is_some() {
                self.reply_settings(
                    reg,
                    token,
                    false,
                    Some("Change editor settings and theme following separately".into()),
                );
                return;
            }
        }
        // This policy changes no geometry. A repeated value must not redraw or
        // re-inspect dialogs; Settings still gets the normal saved reply.
        if let Some(enabled) = patch.auto_trust_projects {
            if patch
                == (uniterm_proto::SettingsPatch {
                    auto_trust_projects: Some(enabled),
                    ..Default::default()
                })
            {
                let changed = self.config.auto_trust_projects != enabled;
                self.config.auto_trust_projects = enabled;
                if changed {
                    let clients: Vec<_> = self
                        .clients
                        .iter()
                        .filter(|(_, client)| client.attached && client.direct.is_none())
                        .map(|(token, _)| *token)
                        .collect();
                    for client in clients {
                        self.reply_settings(reg, client, false, None);
                    }
                    if enabled {
                        let panes: Vec<_> = self.panes.keys().copied().collect();
                        for pane in panes {
                            self.maybe_auto_approve(reg, pane);
                        }
                    }
                }
                self.agents.send(uniterm_proto::CoreToAgent::ConfigSave {
                    client: token.0 as u64,
                    text: self.config.to_text(),
                });
                return;
            }
        }
        // Combined Projects is a client-driven presentation preference; toggling it
        // changes no terminal geometry and an unchanged value emits no repaint.
        if let Some(enabled) = patch.combined_projects {
            if patch
                == (uniterm_proto::SettingsPatch {
                    combined_projects: Some(enabled),
                    ..Default::default()
                })
            {
                if self.config.combined_projects == enabled {
                    self.reply_settings(reg, token, true, None);
                    return;
                }
                self.config.combined_projects = enabled;
                if !enabled {
                    let mut cleared = Vec::new();
                    for (&client_token, client) in &mut self.clients {
                        if !client.remote && client.combined_projects.take().is_some() {
                            client.combined_project_scroll = 0;
                            cleared.push(client_token);
                        }
                    }
                    for client_token in cleared {
                        self.repaint_chrome_client(reg, client_token);
                    }
                }
                let clients: Vec<_> = self
                    .clients
                    .iter()
                    .filter(|(_, client)| client.attached && client.direct.is_none())
                    .map(|(token, _)| *token)
                    .collect();
                for client in clients {
                    self.reply_settings(reg, client, false, None);
                }
                self.agents.send(uniterm_proto::CoreToAgent::ConfigSave {
                    client: token.0 as u64,
                    text: self.config.to_text(),
                });
                return;
            }
        }
        let widths = patch.tab_widths;
        if [widths.tabs, widths.sub_tabs]
            .into_iter()
            .flatten()
            .any(|w| !uniterm_core::config::TAB_WIDTH_RANGE.contains(&w))
        {
            self.reply_settings(
                reg,
                token,
                false,
                Some("Tab minimum widths must be between 4 and 80 cells".into()),
            );
            return;
        }
        let tab_label_alignment = match patch.tab_label_alignment.as_deref() {
            Some(value) => match uniterm_core::TabLabelAlignment::parse(value) {
                Some(alignment) => Some(alignment),
                None => {
                    self.reply_settings(
                        reg,
                        token,
                        false,
                        Some("Tab label alignment must be left, center, or right".into()),
                    );
                    return;
                }
            },
            None => None,
        };
        if let Some(retention) = patch.inbox_retention {
            if patch
                == (uniterm_proto::SettingsPatch {
                    inbox_retention: Some(retention),
                    ..Default::default()
                })
            {
                if retention != self.config.inbox_retention {
                    self.set_inbox_retention(retention);
                }
                // A previous save may have failed after the running board adopted this value.
                self.agents.send(uniterm_proto::CoreToAgent::ConfigSave {
                    client: token.0 as u64,
                    text: self.config.to_text(),
                });
                return;
            }
        }
        // Tab strip edits affect chrome only. Follow focus once on a width change.
        if (patch.tab_label_alignment.is_some() || widths != Default::default())
            && patch
                == (uniterm_proto::SettingsPatch {
                    tab_label_alignment: patch.tab_label_alignment.clone(),
                    tab_widths: widths,
                    ..Default::default()
                })
        {
            let width_changed = self.apply_tab_widths(widths);
            let alignment = tab_label_alignment.unwrap_or(self.config.tab_label_alignment);
            if width_changed || alignment != self.config.tab_label_alignment {
                self.config.tab_label_alignment = alignment;
                self.repaint_visible_chrome(reg);
                self.broadcast_settings(reg);
            }
            self.agents.send(uniterm_proto::CoreToAgent::ConfigSave {
                client: token.0 as u64,
                text: self.config.to_text(),
            });
            return;
        }
        if (patch.sidebar_width.is_some() || patch.file_sidebar_width.is_some())
            && patch
                == (uniterm_proto::SettingsPatch {
                    sidebar_width: patch.sidebar_width,
                    file_sidebar_width: patch.file_sidebar_width,
                    ..Default::default()
                })
        {
            self.apply_sidebar_width_settings(
                reg,
                token,
                patch.sidebar_width,
                patch.file_sidebar_width,
                true,
            );
            return;
        }
        if patch.editor.is_some() || patch.editor_rules.is_some() {
            let editor = patch
                .editor
                .take()
                .unwrap_or_else(|| self.config.editor.clone())
                .trim()
                .to_string();
            if editor.is_empty() {
                self.reply_settings(
                    reg,
                    token,
                    false,
                    Some("Default editor command cannot be empty".into()),
                );
                return;
            }
            let editor_rules = match patch.editor_rules.take() {
                Some(value) => match Config::parse_editor_rules(&value) {
                    Ok(rules) => rules,
                    Err(error) => {
                        self.reply_settings(reg, token, false, Some(error));
                        return;
                    }
                },
                None => self.config.editor_rules.clone(),
            };
            self.agents
                .send(uniterm_proto::CoreToAgent::EditorSettingsValidate {
                    client: token.0 as u64,
                    editor,
                    editor_rules,
                });
            return;
        }
        let guardrail_allowed_projects = match patch.guardrail_allowed_projects.take() {
            Some(value) => match Config::parse_guardrail_allowed_projects(&value) {
                Ok(selectors) => Some(selectors),
                Err(error) => {
                    self.reply_settings(reg, token, false, Some(error));
                    return;
                }
            },
            None => None,
        };
        if let Some(enabled) = patch.follow_omarchy_theme {
            if patch.theme.is_none() {
                self.set_theme_following(reg, enabled);
            }
        }
        if let Some(retention) = patch.inbox_retention {
            self.set_inbox_retention(retention);
        }
        if let Some(alignment) = tab_label_alignment {
            self.config.tab_label_alignment = alignment;
        }
        if let Some(theme) = patch.theme {
            self.config.follow_omarchy_theme = false;
            self.configure_theme_watcher();
            let old = self.config.theme;
            self.config.select_theme(&theme);
            self.omarchy.manual_theme = Some(self.config.theme);
            let selected = self.config.theme;
            self.config.theme = old;
            self.apply_effective_theme(reg, selected);
            self.broadcast_settings(reg);
        }
        if let Some(status) = patch.status {
            self.config.status = status;
        }
        if let Some(top) = patch.status_top {
            self.config.status_position = if top {
                StatusPosition::Top
            } else {
                StatusPosition::Bottom
            };
        }
        if let Some(enabled) = patch.run_graph {
            self.config.run_graph = enabled;
            if !enabled && self.today.as_ref().is_some_and(|view| view.graph.is_some()) {
                self.close_today();
            }
        }
        if let Some(sidebar) = patch.sidebar {
            self.config.sidebar = sidebar;
        }
        if let Some(width) = patch.sidebar_width {
            self.config.sidebar_width = width.clamp(16, 40);
        }
        if let Some(sidebar) = patch.file_sidebar {
            self.config.file_sidebar = sidebar;
        }
        if let Some(width) = patch.file_sidebar_width {
            self.config.file_sidebar_width = width.clamp(22, 52);
        }
        let widths_changed = self.apply_tab_widths(widths);
        if let Some(delivery) = patch.notification_delivery {
            self.config.notifications = uniterm_core::NotificationDelivery::parse(&delivery);
            if self.config.notifications == uniterm_core::NotificationDelivery::Off {
                self.pending_notifications.clear();
                self.notification = None;
            }
        }
        if let Some(completion) = patch.notify_completion {
            self.config.notify_completion = completion;
        }
        if let Some(sound) = patch.notification_sound {
            self.config.notification_sound = uniterm_core::NotificationSound::parse(&sound);
        }
        if let Some(file) = patch.notification_sound_file {
            self.config.notification_sound_file = file.trim().to_string();
        }
        let previous_focus_follows_mouse = self.config.focus_follows_mouse;
        let previous_auto_trust_projects = self.config.auto_trust_projects;
        let previous_persist_auto_approve = self.config.persist_auto_approve;
        let previous_combined_projects = self.config.combined_projects;
        if let Some(enabled) = patch.combined_projects {
            self.config.combined_projects = enabled;
            if !enabled {
                for client in self.clients.values_mut() {
                    if !client.remote {
                        client.combined_projects = None;
                        client.combined_project_scroll = 0;
                    }
                }
            }
        }
        if let Some(focus) = patch.focus_follows_mouse {
            self.config.focus_follows_mouse = focus;
        }
        if let Some(freeze) = patch.freeze_on_select {
            self.config.freeze_on_select = freeze;
        }
        if let Some(copy) = patch.copy_on_select {
            self.config.copy_on_select = copy;
        }
        if let Some(confirm) = patch.confirm_close {
            self.config.confirm_close = confirm;
        }
        if let Some(confirm) = patch.confirm_tab_close {
            self.config.confirm_tab_close = confirm;
        }
        if let Some(limit) = patch.scrollback_limit {
            self.config.scrollback_limit = limit.clamp(100, 1_000_000);
            for pane in self.panes.values_mut() {
                pane.term.set_scrollback_limit(self.config.scrollback_limit);
            }
        }
        if let Some(enabled) = patch.auto_trust_projects {
            self.config.auto_trust_projects = enabled;
        }
        if let Some(enabled) = patch.persist_auto_approve {
            self.config.persist_auto_approve = enabled;
        }
        if let Some(enabled) = patch.auto_update_connectors {
            self.config.auto_update_connectors = enabled;
        }
        if let Some(enabled) = patch.auto_track_tasks {
            if self.config.auto_track_tasks != enabled {
                self.agents
                    .send(uniterm_proto::CoreToAgent::TaskTrackingSet { enabled });
                self.config.auto_track_tasks = enabled;
            }
        }
        if let Some(enabled) = patch.auto_tab_names {
            if enabled && !self.config.auto_tab_names {
                for (&pane, current) in &self.panes {
                    if let Some(pid) = current.foreground_pid {
                        self.agents
                            .send(uniterm_proto::CoreToAgent::PaneProcessName { pane, pid });
                    }
                }
            }
            self.config.auto_tab_names = enabled;
            for pane in self.panes.values_mut() {
                pane.auto_name_enabled = enabled;
                if !enabled {
                    pane.process_name_probe = None;
                }
            }
        }
        if let Some(enabled) = patch.switcher_enabled {
            self.config.switcher_enabled = enabled;
        }
        if let Some(enabled) = patch.auto_install_connectors {
            self.config.auto_install_connectors = enabled;
        }
        if let Some(restore) = patch.restore {
            self.config.restore = restore;
        }
        if let Some(limit) = patch.guardrail_max_active_runs {
            self.config.guardrails.max_active_runs =
                limit.clamp(1, uniterm_core::GUARDRAIL_MAX_ACTIVE_RUNS);
        }
        if let Some(limit) = patch.guardrail_max_role_panes {
            self.config.guardrails.max_role_panes =
                limit.clamp(1, uniterm_core::GUARDRAIL_MAX_ROLE_PANES);
        }
        if let Some(limit) = patch.guardrail_max_iterations {
            self.config.guardrails.max_iterations =
                limit.clamp(1, uniterm_core::GUARDRAIL_MAX_ITERATIONS);
        }
        if let Some(minutes) = patch.guardrail_max_elapsed_minutes {
            let max_minutes = uniterm_core::GUARDRAIL_MAX_ELAPSED_SECONDS / 60;
            self.config.guardrails.max_elapsed_seconds = minutes.clamp(1, max_minutes) * 60;
        }
        if let Some(selectors) = guardrail_allowed_projects {
            self.config.guardrail_allowed_projects = selectors;
        }
        if self.file_manager_visible() {
            self.sync_file_manager(false);
        } else {
            self.files.focused = false;
            self.stop_file_watches();
        }
        self.relayout();
        self.full_repaint_all(reg);
        if widths_changed
            || self.config.focus_follows_mouse != previous_focus_follows_mouse
            || self.config.auto_trust_projects != previous_auto_trust_projects
            || self.config.persist_auto_approve != previous_persist_auto_approve
            || self.config.combined_projects != previous_combined_projects
        {
            let clients: Vec<_> = self
                .clients
                .iter()
                .filter(|(_, client)| client.attached && client.direct.is_none())
                .map(|(token, _)| *token)
                .collect();
            for client in clients {
                self.reply_settings(reg, client, false, None);
            }
        }
        if self.config.auto_trust_projects && !previous_auto_trust_projects {
            let panes: Vec<_> = self.panes.keys().copied().collect();
            for pane in panes {
                self.maybe_auto_approve(reg, pane);
            }
        }
        self.agents.send(uniterm_proto::CoreToAgent::ConfigSave {
            client: token.0 as u64,
            text: self.config.to_text(),
        });
    }

    /// Create a task, append it to the event log, and keep the projection.
    fn create_task(&mut self, title: &str, status: uniterm_core::TaskStatus) -> u64 {
        let id = self.tasks.next_id();
        self.append_event(crate::eventlog::LogEvent::TaskCreated {
            id,
            title: title.to_string(),
            status,
        });
        self.tasks.insert(id, title, status);
        self.tasks.touch(id, self.log.current_sequence());
        id
    }

    fn set_task_details(
        &mut self,
        id: u64,
        notes: &str,
        context: uniterm_core::tasks::TaskContext,
    ) {
        if self
            .tasks
            .get(id)
            .is_none_or(|task| task.notes == notes && task.context == context)
        {
            return;
        }
        self.append_event(crate::eventlog::LogEvent::TaskDetailsUpdated {
            id,
            notes: notes.to_string(),
            context: context.clone(),
        });
        self.tasks.set_details(id, notes, context);
        self.index_task_owner(id);
        self.tasks.touch(id, self.log.current_sequence());
    }

    /// Materialize only one selected task, never lifetime history.
    fn task_detail(&self, id: u64) -> Option<uniterm_proto::TaskEntry> {
        let t = self.tasks.get(id)?;
        let run = self
            .run_graph
            .run_for_task(id)
            .and_then(|id| self.run_entry(id));
        let project = run.as_ref().map(|r| r.project).or(t.context.project);
        let panes = run
            .as_ref()
            .map(|r| r.panes.clone())
            .unwrap_or_else(|| t.context.pane.into_iter().collect());
        let agents: Vec<_> = panes
            .into_iter()
            .filter_map(|pane| self.fleet_entry(pane))
            .filter(|agent| {
                run.as_ref().is_some_and(|run| agent.run == Some(run.id))
                    || (t.context.pane == Some(agent.pane_id)
                        && t.context.invocation.is_some()
                        && self.timeline_invocations.get(&agent.pane_id).copied()
                            == t.context.invocation)
            })
            .collect();
        let waiting = self
            .waiting_snapshot()
            .into_iter()
            .filter(|item| {
                agents.iter().any(|a| a.waiting == Some(item.id))
                    || run
                        .as_ref()
                        .is_some_and(|r| !r.status.terminal() && r.panes.contains(&item.pane))
            })
            .collect();
        Some(uniterm_proto::TaskEntry {
            id: t.id,
            title: t.title.clone(),
            status: t.status,
            notes: t.notes.clone(),
            context: t.context.clone(),
            updated: t.updated,
            project_name: self
                .projects
                .iter()
                .find(|p| Some(p.id) == project)
                .map(|p| p.name.clone()),
            active_project: project == Some(self.active_project),
            artifacts: run
                .as_ref()
                .map(|r| self.artifact_snapshot(None, Some(r.id), false))
                .unwrap_or_default(),
            run,
            agents,
            waiting,
        })
    }

    fn task_project(&self, task: &uniterm_core::Task) -> Option<ProjectId> {
        self.run_graph
            .run_for_task(task.id)
            .and_then(|id| self.run_graph.run(id))
            .map(|run| run.project)
            .or(task.context.project)
    }

    /// Filtering reads durable text by reference; only bounded summaries are cloned.
    fn task_page(
        &self,
        query: &uniterm_proto::TaskQuery,
    ) -> (
        Vec<uniterm_proto::TaskEntry>,
        usize,
        uniterm_proto::TaskQuery,
    ) {
        let search = query.search.to_lowercase();
        let mut tasks: Vec<_> = self
            .tasks
            .ordered()
            .into_iter()
            .filter(|t| {
                (!query.project_only || self.task_project(t) == Some(self.active_project))
                    && match query.filter {
                        1 => matches!(
                            t.status,
                            uniterm_core::TaskStatus::Doing | uniterm_core::TaskStatus::Blocked
                        ),
                        2 => t.status == uniterm_core::TaskStatus::Todo,
                        3 => t.status == uniterm_core::TaskStatus::Done,
                        _ => true,
                    }
                    && (search.is_empty()
                        || [
                            &t.title,
                            &t.notes,
                            t.context.prompt.as_deref().unwrap_or(""),
                            t.context.provider.as_deref().unwrap_or(""),
                        ]
                        .iter()
                        .any(|text| text.to_lowercase().contains(&search))
                        || t.context
                            .role_providers
                            .iter()
                            .any(|role| role.provider.to_lowercase().contains(&search))
                        || self
                            .run_graph
                            .run_for_task(t.id)
                            .and_then(|id| self.run_graph.run(id))
                            .is_some_and(|run| {
                                run.roles.iter().any(|id| {
                                    self.run_graph.role(*id).is_some_and(|role| {
                                        role.provider.to_lowercase().contains(&search)
                                    })
                                })
                            }))
            })
            .collect();
        if query.recent {
            tasks.sort_by_key(|t| std::cmp::Reverse((t.updated, t.id)));
        }
        let total = tasks.len();
        let mut query = query.clone();
        if let Some(index) = query
            .selected
            .and_then(|id| tasks.iter().position(|t| t.id == id))
        {
            query.offset = index / uniterm_proto::TASK_PAGE_SIZE * uniterm_proto::TASK_PAGE_SIZE;
        }
        query.offset = query.offset.min(
            total.saturating_sub(1) / uniterm_proto::TASK_PAGE_SIZE * uniterm_proto::TASK_PAGE_SIZE,
        );
        let short = |text: &str| text.chars().take(256).collect::<String>();
        let items = tasks
            .into_iter()
            .skip(query.offset)
            .take(uniterm_proto::TASK_PAGE_SIZE)
            .map(|t| {
                let project = self.task_project(t);
                uniterm_proto::TaskEntry {
                    id: t.id,
                    title: short(&t.title),
                    status: t.status,
                    notes: short(&t.notes),
                    context: uniterm_core::tasks::TaskContext {
                        project,
                        pane: t.context.pane,
                        invocation: t.context.invocation,
                        source_task: t.context.source_task,
                        provider: t.context.provider.as_deref().map(short),
                        ..Default::default()
                    },
                    updated: t.updated,
                    project_name: self
                        .projects
                        .iter()
                        .find(|p| Some(p.id) == project)
                        .map(|p| short(&p.name)),
                    active_project: project == Some(self.active_project),
                    run: None,
                    agents: Vec::new(),
                    artifacts: Vec::new(),
                    waiting: Vec::new(),
                }
            })
            .collect();
        (items, total, query)
    }

    fn encoded_task_detail(&mut self, id: u64) -> Option<(u64, std::sync::Arc<[u8]>)> {
        let revision = self.log.current_sequence();
        if let Some((task, cached_revision, bytes)) = &self.task_detail_cache {
            if *task == id && *cached_revision == revision {
                return Some((revision, bytes.clone()));
            }
        }
        let task = self.task_detail(id)?;
        let bytes: std::sync::Arc<[u8]> =
            serde_json::to_vec(&task).expect("task serializes").into();
        self.task_detail_cache = Some((id, revision, bytes.clone()));
        Some((revision, bytes))
    }

    /// One immutable detail snapshot per client allows arbitrary old text without
    /// filling the output queue. The next chunk is sent only when requested.
    fn reply_task_detail(
        &mut self,
        reg: &Registry,
        token: Token,
        id: u64,
        offset: usize,
        compose: bool,
    ) {
        if offset == 0 {
            let Some((revision, bytes)) = self.encoded_task_detail(id) else {
                self.reply_task_detail_error(reg, token, id, "Task no longer exists");
                return;
            };
            if let Some(client) = self.clients.get_mut(&token) {
                client.task_detail = Some((id, revision, compose, bytes));
                if !compose {
                    client.task_query.selected = Some(id);
                }
            }
        }
        if self.clients.get(&token).is_some_and(|client| {
            client
                .task_detail
                .as_ref()
                .is_none_or(|(task, _, _, bytes)| *task != id || offset > bytes.len())
        }) {
            self.reply_task_detail_error(
                reg,
                token,
                id,
                "Task detail transfer expired; select the task again",
            );
            return;
        }
        if let Some(client) = self.clients.get_mut(&token) {
            if let Some((_, revision, compose, bytes)) = &client.task_detail {
                let end = offset
                    .saturating_add(uniterm_proto::TASK_DETAIL_CHUNK_SIZE)
                    .min(bytes.len());
                let complete = end == bytes.len();
                let chunk = uniterm_proto::TaskDetailChunk {
                    id,
                    offset,
                    total: bytes.len(),
                    revision: *revision,
                    bytes: bytes[offset..end].to_vec(),
                    compose: *compose,
                };
                if complete {
                    client.task_detail = None;
                }
                client.queue(&encode_frame(&ServerMessage::TaskDetail { chunk }));
                client.flush();
                let _ = set_interest(reg, client, token);
            }
        }
    }

    fn reply_task_detail_error(&mut self, reg: &Registry, token: Token, id: u64, error: &str) {
        if let Some(client) = self.clients.get_mut(&token) {
            client.task_detail = None;
            client.queue(&encode_frame(&ServerMessage::TaskDetailError {
                id,
                error: error.into(),
            }));
            client.flush();
            let _ = set_interest(reg, client, token);
        }
    }

    /// Opening Tasks subscribes to one bounded page until the modal closes.
    fn reply_tasks(&mut self, reg: &Registry, token: Token) {
        let Some(query) = self.clients.get(&token).map(|c| c.task_query.clone()) else {
            return;
        };
        let (items, total, query) = self.task_page(&query);
        let bytes = encode_frame(&ServerMessage::Tasks {
            items,
            total,
            query: query.clone(),
            revision: self.log.current_sequence(),
        });
        if let Some(c) = self.clients.get_mut(&token) {
            c.task_query = query;
            c.last_tasks.clone_from(&bytes);
            c.queue(&bytes);
            c.flush();
            let _ = set_interest(reg, c, token);
        }
    }

    fn flush_task_updates(&mut self, reg: &Registry) {
        if !std::mem::take(&mut self.tasks_dirty) {
            return;
        }
        // Identical subscriptions share one projection and one serialization.
        let queries: std::collections::HashSet<_> = self
            .clients
            .values()
            .filter(|c| c.tasks_subscribed)
            .map(|c| c.task_query.clone())
            .collect();
        for query in queries {
            let (items, total, actual) = self.task_page(&query);
            let bytes = encode_frame(&ServerMessage::Tasks {
                items,
                total,
                query: actual.clone(),
                revision: self.log.current_sequence(),
            });
            for (token, client) in &mut self.clients {
                if client.tasks_subscribed
                    && client.task_query == query
                    && client.last_tasks != bytes
                {
                    client.task_query = actual.clone();
                    client.last_tasks.clone_from(&bytes);
                    client.queue(&bytes);
                    client.flush();
                    let _ = set_interest(reg, client, *token);
                }
            }
        }
    }

    fn request_chrome_menu(
        &mut self,
        reg: &Registry,
        client: Token,
        menu: uniterm_proto::ChromeMenu,
        anchor: Rect,
        open_up: bool,
    ) {
        // The repaint removes any prior client-composited dropdown. Queue the
        // new anchor after it so the attach client composites in wire order.
        self.full_repaint_client(reg, client);
        if let Some(client_state) = self.clients.get_mut(&client) {
            client_state.queue(&encode_frame(&ServerMessage::OpenMenu {
                menu,
                x: anchor.x.saturating_add(1),
                y: anchor.y.saturating_add(1),
                width: anchor.w,
                open_up,
            }));
            client_state.flush();
            let _ = set_interest(reg, client_state, client);
        }
    }

    fn select_observatory_tab(&mut self, reg: &Registry, tab: ObservatoryTab) {
        if tab == ObservatoryTab::Overwatch && !self.overwatch.enabled {
            return;
        }
        if tab == self.observatory_tab {
            if tab == ObservatoryTab::Overwatch && !self.overwatch_focused {
                self.overwatch_focused = true;
                self.repaint_chrome_all(reg);
                self.broadcast_nested_input(reg);
            }
            return;
        }
        if self.observatory_tab == ObservatoryTab::Files {
            self.files.focused = false;
            self.stop_file_watches();
        }
        self.overwatch_focused = tab == ObservatoryTab::Overwatch;
        self.observatory_tab = tab;
        self.agents
            .send(uniterm_proto::CoreToAgent::DevServerWatchSet {
                active: tab == ObservatoryTab::WebServers,
            });
        if tab == ObservatoryTab::Files {
            self.sync_file_manager(false);
        }
        self.relayout();
        self.full_repaint_all(reg);
    }

    fn set_inbox_retention(&mut self, retention: uniterm_core::inbox::Retention) {
        self.config.inbox_retention = retention;
        self.agents
            .send(uniterm_proto::CoreToAgent::InboxRetention(retention));
    }

    /// Apply a loaded config and re-lay-out (used by the CLI after `bind`).
    pub fn set_config(&mut self, config: Config) {
        if self.config.auto_track_tasks != config.auto_track_tasks {
            self.agents
                .send(uniterm_proto::CoreToAgent::TaskTrackingSet {
                    enabled: config.auto_track_tasks,
                });
        }
        self.set_inbox_retention(config.inbox_retention);
        self.config = config;
        self.omarchy.manual_theme = Some(self.config.theme);
        self.configure_theme_watcher();
        if self.config.follow_omarchy_theme && self.omarchy.available {
            if let Some(observed) = self.omarchy.observed_theme {
                self.config.theme = self.config.apply_theme_overrides(observed);
            }
        }
        self.recompute_combined_styles();
        for pane in self.panes.values_mut() {
            pane.auto_name_enabled = self.config.auto_tab_names;
            if !pane.auto_name_enabled {
                pane.process_name_probe = None;
            }
            pane.term.set_scrollback_limit(self.config.scrollback_limit);
            pane.term
                .set_default_colors(self.config.theme.foreground, self.config.theme.background);
        }
        if self.file_manager_visible() && !self.projects.is_empty() {
            self.sync_file_manager(false);
        } else {
            self.files.focused = false;
            self.stop_file_watches();
        }
        if !self.windows.is_empty() {
            self.relayout();
        }
    }

    // --- rendering ---------------------------------------------------------

    // --- event handlers ----------------------------------------------------

    /// Enter copy-mode on the active pane.
    fn enter_copy_mode(&mut self, reg: &Registry) {
        let active = self.input_pane();
        let Some(rect) = self.visible_pane_rect(active) else {
            return;
        };
        let freeze_on_select = self.config.freeze_on_select;
        if let Some(pane) = self.panes.get_mut(&active) {
            if pane.copy.is_none() {
                let mut copy = CopyState::new(pane.term.grid(), rect);
                copy.set_freeze_on_select(freeze_on_select);
                pane.copy = Some(copy);
                self.full_repaint_all(reg);
            }
        }
    }

    /// Route a key batch to the active pane's copy-mode handler. Returns whether
    /// the pane was in copy-mode (so the caller knows not to forward to the PTY).
    fn handle_copy_input(&mut self, reg: &Registry, bytes: &[u8]) -> bool {
        let active = self.input_pane();
        let Some(pane) = self.panes.get_mut(&active) else {
            return false;
        };
        let Some(copy) = pane.state.copy.as_mut() else {
            return false;
        };
        let action = copy.handle(bytes, pane.term.grid());
        match action {
            CopyAction::None => {}
            CopyAction::Redraw => self.full_repaint_all(reg),
            CopyAction::Exit => {
                pane.copy = None;
                self.full_repaint_all(reg);
            }
            CopyAction::Copy(text) => {
                pane.copy = None;
                let clip = crate::copymode::osc52(&text);
                self.send_raw_ops(reg, &clip);
                self.full_repaint_all(reg);
            }
        }
        true
    }

    fn shutdown(&mut self, _reg: &Registry) {
        // Clients learn of the stop from `drain_clients_before_exit`, after
        // the loop ends: a collapsed repaint they are still owed goes first,
        // then Exited, and both are actually written.
        // Record the lightweight hierarchy before deleting runtime state. A
        // later start gets fresh shells for these Tabs, never old PTY content.
        self.persist_workspace_definition();
        // Clean shutdown drops the terminal snapshot, which is the crash
        // marker: its absence tells the next start to rebuild structure from
        // the catalog. The event stream is retained, because tasks, the run
        // graph, the artifact ledger, and the audit trail are projections of
        // it and must outlive an intentional stop.
        if self.has_unavailable_panes_on_stop() {
            // Keep the only retry copy of a known failure.
            self.persist_unavailable_on_stop();
        } else {
            self.agents
                .send(uniterm_proto::CoreToAgent::SnapshotDelete {
                    name: self.name.clone(),
                });
        }
        self.cold_restore.clear();
        // The runtime applies messages in order, so a checkpoint falling due
        // later in this poll batch would recreate the snapshot and turn the
        // next start into a crash restore. Freeze durable writes now; the
        // socket and PTYs still drain normally.
        self.event_writes_enabled = false;
        self.running = false;
    }

    /// Rename the session: the socket file moves (the bound listener keeps
    /// serving; new attaches and the switcher use the new path), and the
    /// snapshot + event log follow so restore and observability stay keyed to
    /// the session. Ignored when the name is empty, unchanged, or taken.
    fn rename_session(&mut self, name: &str, requester: Option<Token>) -> bool {
        if !self.event_writes_enabled
            || self.preparing_workspace_rename.is_some()
            || uniterm_proto::validate_workspace_name(name).is_err()
            || name == self.name
        {
            return false;
        }
        let new_path = self.sock_path.with_file_name(format!("{name}.sock"));
        let Ok(ownership) = WorkspaceLock::acquire(&new_path) else {
            return false;
        };
        if new_path.exists()
            || crate::persist::exists(name)
            || crate::eventlog::exists(name)
            || crate::workspace_catalog::exists(name)
        {
            return false;
        }
        self.preparing_workspace_rename = Some(PreparingWorkspaceRename {
            new: name.to_owned(),
            ownership,
            requester,
        });
        self.agents
            .send(uniterm_proto::CoreToAgent::PrepareWorkspaceRename {
                old: self.name.clone(),
                new: name.to_owned(),
                socket: self.sock_path.clone(),
            });
        true
    }

    fn reply_rename_failure(&mut self, reg: &Registry, token: Token, error: String) {
        if let Some(client) = self.clients.get_mut(&token) {
            client.queue(&encode_frame(&ServerMessage::WorkspaceRenameFailed {
                error,
            }));
            client.flush();
            let _ = set_interest(reg, client, token);
        }
    }

    fn finish_workspace_rename(
        &mut self,
        reg: &Registry,
        old: String,
        new: String,
        result: Result<(), String>,
    ) {
        if old != self.name
            || self
                .preparing_workspace_rename
                .as_ref()
                .is_none_or(|p| p.new != new)
        {
            return;
        }
        let Some(prepared) = self.preparing_workspace_rename.take() else {
            return;
        };
        if let Err(error) = result {
            eprintln!("uniterm: Workspace rename failed: {error}");
            if let Some(token) = prepared.requester {
                self.reply_rename_failure(reg, token, error);
            }
            return;
        }
        let new_lock = prepared.ownership;
        let new_path = self.sock_path.with_file_name(format!("{new}.sock"));
        // The old-name snapshot is orphaned; persist() below writes the new one.
        self.agents
            .send(uniterm_proto::CoreToAgent::SnapshotDelete {
                name: self.name.clone(),
            });
        if self.workspace_catalog_enabled {
            self.agents
                .send(uniterm_proto::CoreToAgent::WorkspaceCatalogRename {
                    old: self.name.clone(),
                    new: new.clone(),
                });
        }
        self.agents.send(uniterm_proto::CoreToAgent::ControlRename {
            workspace: new.clone(),
            path: new_path
                .with_extension("control.sock")
                .to_string_lossy()
                .into_owned(),
        });
        let old_log_name = self.name.clone();
        self.append_event(crate::eventlog::LogEvent::WorkspaceRenamed {
            old: old_log_name.clone(),
            new: new.clone(),
        });
        self.log.rename_projection(&new);
        let request = self.log.current_sequence();
        if let Some(ownership) = self.workspace_lock.replace(new_lock) {
            self.pending_workspace_renames.insert(
                request,
                PendingWorkspaceRename {
                    requester: prepared.requester,
                    old: old_log_name.clone(),
                    new: new.clone(),
                    _ownership: ownership,
                },
            );
        }
        self.agents.send(uniterm_proto::CoreToAgent::EventRename {
            request,
            old: old_log_name,
            new: new.clone(),
        });
        self.sock_path = new_path;
        self.name = new;
        self.last_catalog_line = None;
        self.pending_catalog_line = None;
        // Tell attached clients so their notion of "my socket" follows.
        let note = encode_frame(&ServerMessage::SessionRenamed {
            name: self.name.clone(),
        });
        for (tok, c) in self.clients.iter_mut() {
            if c.attached {
                c.queue(&note);
                c.flush();
                let _ = set_interest(reg, c, *tok);
            }
        }
        // Renaming starts a new Inbox epoch and releases every claim.
        self.rearm_inbox_readers(reg);
        self.full_repaint_all(reg); // the status line shows the new name
        self.persist();
    }

    /// The session name (socket stem), used for the snapshot filename.
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Keep the socket discoverable until the runtime has flushed the final
        // Workspace definition and cleanup messages queued by shutdown.
        let owned = self.workspace_lock.is_some() && !self.agents.awaiting_handoff();
        self.agents.shutdown_retaining((
            self.workspace_lock.take(),
            std::mem::take(&mut self.pending_workspace_renames),
            self.preparing_workspace_rename.take(),
        ));
        if owned {
            let _ = remove_socket_if_unchanged(&self.sock_path, self.socket_identity);
        }
    }
}

fn sanitize_metadata_key(key: &str) -> String {
    key.trim()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        .take(32)
        .collect()
}

fn system_hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|hostname| !hostname.is_empty())
        .map(|hostname| sanitize_chrome_text(&hostname, 255))
        .filter(|hostname| !hostname.is_empty())
        .unwrap_or_else(|| "localhost".into())
}

/// Convert the shell's cooperative OSC 7 file URI into a local absolute path.
///
/// The authority is intentionally ignored: shells commonly include the local
/// hostname, while the PTY already has the same filesystem authority as the
/// process that emitted the report. Relative paths and malformed escapes are
/// rejected so they cannot turn into a surprising restore directory.
fn osc7_working_directory(uri: &str) -> Option<PathBuf> {
    let encoded = if let Some(rest) = uri.strip_prefix("file://") {
        if rest.starts_with('/') {
            rest
        } else {
            &rest[rest.find('/')?..]
        }
    } else {
        let rest = uri.strip_prefix("file:")?;
        rest.starts_with('/').then_some(rest)?
    };

    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = hex_digit(*bytes.get(index + 1)?)?;
            let low = hex_digit(*bytes.get(index + 2)?)?;
            let byte = high * 16 + low;
            if byte == 0 {
                return None;
            }
            decoded.push(byte);
            index += 3;
        } else {
            if bytes[index] == 0 || bytes[index].is_ascii_control() {
                return None;
            }
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    let path = PathBuf::from(String::from_utf8(decoded).ok()?);
    path.is_absolute().then_some(path)
}

fn update_working_directory(cached: &mut Option<PathBuf>, reported: Option<&str>) -> bool {
    let Some(path) = reported.and_then(osc7_working_directory) else {
        return false;
    };
    if cached.as_ref() == Some(&path) {
        return false;
    }
    *cached = Some(path);
    true
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn pane_input_has_capacity(pending: usize, incoming: usize) -> bool {
    pending.saturating_add(incoming) <= MAX_PENDING_INPUT
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn file_manager_menu_dispatches_folder_file_parent_and_root_without_io() {
        use super::reaper::common;
        common::isolate_state();
        let name = common::unique_workspace_name();
        let dir = common::socket_root().join(&name);
        std::fs::create_dir_all(&dir).unwrap();
        let (mut server, mut poll) = Server::bind_internal(
            &dir.join(format!("{name}.sock")),
            "/bin/sh",
            &[],
            120,
            24,
            false,
        )
        .unwrap();
        let requests = server.agents.capture_requests();
        server.files.root = "/project".into();
        let project = server.files.project;
        for (target, expected) in [
            (
                ContextTarget::FileRoot {
                    path: "/project".into(),
                    show_hidden: false,
                },
                "/project",
            ),
            (
                ContextTarget::File {
                    path: "/project/目录 with spaces".into(),
                    name: "目录 with spaces".into(),
                    is_dir: true,
                    expanded: false,
                },
                "/project/目录 with spaces",
            ),
            (
                ContextTarget::File {
                    path: "/project/目录 with spaces/file.txt".into(),
                    name: "file.txt".into(),
                    is_dir: false,
                    expanded: false,
                },
                "/project/目录 with spaces",
            ),
        ] {
            let mut menu = ContextMenu::new(target, 90, 20);
            let index = menu
                .items()
                .iter()
                .position(|item| item.action == ContextAction::OpenFileManager)
                .unwrap();
            let rect = menu.rect(120, 24);
            let pointer = menu
                .action_at(120, 24, rect.x + 1, rect.y + 1 + index as u16)
                .unwrap();
            assert_eq!(pointer, ContextAction::OpenFileManager);
            menu.selected = index;
            assert_eq!(
                menu.handle(120, 24, b"\r"),
                crate::context_menu::ContextInput::Run(pointer)
            );
            server.run_file_context_action(poll.registry(), menu, pointer);
            let request = requests
                .try_iter()
                .find(|request| {
                    matches!(request, uniterm_proto::CoreToAgent::FileManagerOpen { .. })
                })
                .unwrap();
            assert!(
                matches!(request, uniterm_proto::CoreToAgent::FileManagerOpen { project: id, root, directory } if id == project && root == "/project" && directory == expected)
            );
        }
        server.on_agent_reply(
            poll.registry(),
            uniterm_proto::AgentToCore::FileManagerOpened {
                project,
                root: "/old-project-root".into(),
                error: Some("stale".into()),
            },
        );
        assert!(server.files.error.is_none());
        server.on_agent_reply(
            poll.registry(),
            uniterm_proto::AgentToCore::FileManagerOpened {
                project,
                root: "/project".into(),
                error: Some("desktop unavailable".into()),
            },
        );
        assert_eq!(server.files.error.as_deref(), Some("desktop unavailable"));
        server.files.error = Some("newer file operation failed".into());
        server.on_agent_reply(
            poll.registry(),
            uniterm_proto::AgentToCore::FileManagerOpened {
                project,
                root: "/project".into(),
                error: None,
            },
        );
        assert_eq!(
            server.files.error.as_deref(),
            Some("newer file operation failed")
        );
        server.retire_all_ptys(&mut poll);
    }

    #[test]
    fn remote_search_path_accepts_only_bounded_absolute_entries() {
        assert_eq!(
            normalize_remote_search_path(vec![
                "/home/test/bin".into(),
                "/usr/bin".into(),
                "/home/test/bin".into(),
            ]),
            Some(vec!["/home/test/bin".into(), "/usr/bin".into()])
        );
        assert_eq!(normalize_remote_search_path(Vec::new()), None);
        assert_eq!(
            normalize_remote_search_path(vec!["relative/bin".into()]),
            None
        );
        assert_eq!(
            normalize_remote_search_path(vec!["/bin".into(); MAX_REMOTE_SEARCH_PATH_ENTRIES + 1]),
            None
        );
    }

    #[test]
    fn remote_search_path_widens_but_never_narrows_agent_lookup() {
        let existing = vec!["/usr/bin".to_string(), "/opt/agents/bin".to_string()];
        let merged = merge_search_paths(
            vec!["/home/u/.local/bin".to_string(), "/usr/bin".to_string()],
            &existing,
        );
        assert_eq!(
            merged,
            vec![
                "/home/u/.local/bin".to_string(),
                "/usr/bin".to_string(),
                "/opt/agents/bin".to_string()
            ]
        );
    }

    #[test]
    fn slow_client_queue_is_bounded_and_disconnected() {
        let (stream, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        let mut client = Client {
            stream: UnixStream::from_std(stream),
            session: ClientSession {
                attached: true,
                cols: 80,
                rows: 24,
                ..Default::default()
            },
        };
        client.queue(&vec![0; MAX_PENDING_CLIENT]);
        assert_eq!(client.outbuf.len(), MAX_PENDING_CLIENT);
        client.queue(&[1]);
        assert!(client.dead);
        assert!(client.outbuf.is_empty());
    }

    #[test]
    fn protocol_output_before_first_render_does_not_defer_the_frame() {
        let (stream, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_millis(200)))
            .unwrap();
        let mut client = Client {
            stream: UnixStream::from_std(stream),
            session: ClientSession {
                attached: true,
                cols: 120,
                rows: 40,
                ..Default::default()
            },
        };
        let title = encode_frame(&ServerMessage::WindowTitle {
            title: "host: Work".into(),
        });
        let render = encode_frame(&ServerMessage::RenderOps(b"first frame".to_vec()));
        let nested = encode_frame(&ServerMessage::NestedInput { enabled: false });

        client.queue(&title);
        client.queue_render(&render);
        client.queue(&nested);
        assert!(!client.repaint_pending);
        client.flush();

        assert!(!client.wants_write());
        assert!(client.render_end.is_none());
        let expected = [title, render, nested].concat();
        let mut received = vec![0; expected.len()];
        peer.read_exact(&mut received).unwrap();
        assert_eq!(received, expected);
    }

    #[test]
    fn backpressured_render_bursts_collapse_to_one_repaint() {
        let (stream, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        let mut client = Client {
            stream: UnixStream::from_std(stream),
            session: ClientSession {
                attached: true,
                cols: 480,
                rows: 135,
                ..Default::default()
            },
        };
        let first = vec![0; 2 * 1024 * 1024];
        let later = vec![1; 2 * 1024 * 1024];
        client.queue_render(&first);
        for _ in 0..16 {
            client.queue_render(&later);
        }

        assert_eq!(client.outbuf.len(), first.len());
        assert!(client.repaint_pending);
        assert!(!client.dead);
        let before = client.out_offset;
        client.flush();
        assert_eq!(client.out_offset, before);
    }

    #[test]
    fn osc7_working_directories_are_absolute_and_percent_decoded() {
        assert_eq!(
            osc7_working_directory("file://work-laptop/Users/dev/Work/Uniterm%20CLI"),
            Some(PathBuf::from("/Users/dev/Work/Uniterm CLI"))
        );
        assert_eq!(
            osc7_working_directory("file:///tmp/project"),
            Some(PathBuf::from("/tmp/project"))
        );
        assert_eq!(
            osc7_working_directory("file:/tmp/project"),
            Some(PathBuf::from("/tmp/project"))
        );
        assert_eq!(osc7_working_directory("file:relative"), None);
        assert_eq!(osc7_working_directory("file:///tmp/bad%2"), None);
        assert_eq!(osc7_working_directory("https://example.com/tmp"), None);
    }

    #[test]
    fn cwd_cache_advances_only_for_a_new_valid_osc7_path() {
        let mut cwd = Some(PathBuf::from("/work/old"));
        assert!(!update_working_directory(
            &mut cwd,
            Some("file:///work/old")
        ));
        assert!(!update_working_directory(&mut cwd, Some("file:relative")));
        assert!(update_working_directory(
            &mut cwd,
            Some("file://host/work/new")
        ));
        assert_eq!(cwd, Some(PathBuf::from("/work/new")));
    }

    #[test]
    fn pane_input_capacity_rejects_only_overflow() {
        assert!(pane_input_has_capacity(MAX_PENDING_INPUT, 0));
        assert!(pane_input_has_capacity(MAX_PENDING_INPUT - 1, 1));
        assert!(!pane_input_has_capacity(MAX_PENDING_INPUT, 1));
        assert!(!pane_input_has_capacity(usize::MAX, 1));
    }

    #[test]
    fn sidebar_scope_uses_full_and_compact_labels() {
        assert_eq!(SidebarScope::Project.label(23), "project");
        assert_eq!(SidebarScope::Workspace.label(23), "workspace");
        assert_eq!(SidebarScope::Project.label(15), "proj");
        assert_eq!(SidebarScope::Workspace.label(15), "all");
    }
}

#[cfg(test)]
#[path = "server/rename_tests.rs"]
mod rename_tests;
