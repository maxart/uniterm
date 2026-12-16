//! The private local engine protocol is streamed a Pane at a time so large
//! histories do not need a second fleet-sized buffer in the source process.

use super::*;
use crate::server::{
    BoundWorkspace, ClientSession, PaneState, PtyProcess, Server, Terminal, ViewportDelivery,
    MAX_CLIENTS, VIEWPORT_WRITE_TIMEOUT,
};
use bincode::Options;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;
use std::time::{Duration, Instant};
use uniterm_proto::{HandoffControlListeners, HandoffControlState, HandoffListener, PaneId};

#[derive(Serialize, Deserialize)]
struct ListenerId {
    path: (u64, u64),
    socket: (u64, u64),
}

impl From<&HandoffListener> for ListenerId {
    fn from(fd: &HandoffListener) -> Self {
        Self {
            path: fd.identity,
            socket: fd.socket_identity,
        }
    }
}

impl ListenerId {
    fn adopt(self, fd: OwnedFd) -> HandoffListener {
        HandoffListener {
            file: std::sync::Arc::new(File::from(fd)),
            identity: self.path,
            socket_identity: self.socket,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Header {
    workspace: String,
    sequence: u64,
    attach: ListenerId,
    // A filesystem rename preserves the kernel socket's original bind address.
    attach_bound_path: std::path::PathBuf,
    control: ListenerId,
    manager: Option<ListenerId>,
    inbox: ListenerId,
    // The model frame includes the tracked listeners only when populated.
    // Older readers reject the extended binary frame before they vote ready.
    #[serde(default)]
    tracked_listeners: bool,
    // Older senders cannot retry rights under Darwin stream backpressure.
    #[serde(default)]
    retries_rights: bool,
    panes: usize,
    clients: usize,
    requester: usize,
    // Indexed like the transferred descriptors. Old headers omit this field.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    blocked_viewports: BTreeMap<usize, ViewportCheckpoint>,
    // Keep background terminals from acknowledging results during a live upgrade.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    unfocused_clients: BTreeSet<usize>,
    // Correlate the first post-handoff refresh for older clients too.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    inbox_requests: BTreeMap<usize, u64>,
    // Each attachment's opt-in combined Projects rail and its scroll offset.
    // The client sends a rail only when its aggregate changes, so the engine
    // must carry it across its own upgrade. Old headers omit this field.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    combined_rails: CombinedRails,
}

fn restore_inbox_request(
    requests: &mut BTreeMap<usize, u64>,
    index: usize,
    session: &mut ClientSession,
) -> io::Result<()> {
    if let Some(request) = requests.remove(&index) {
        if !session.attached || !session.inbox_reader || session.direct_only || request == 0 {
            return Err(invalid(
                "Inbox request belongs to an inactive reader or generation",
            ));
        }
        session.inbox_request = request;
    }
    Ok(())
}

type CombinedRails = BTreeMap<usize, (uniterm_proto::CombinedProjectsView, usize)>;

// A rail belongs to a full attachment. It re-enters through the same bounds
// and sanitizing as a live message, so a checkpoint is no way around them.
fn restore_combined_rail(
    rails: &mut CombinedRails,
    index: usize,
    session: &mut ClientSession,
    theme: &uniterm_core::Theme,
) {
    if let Some((view, scroll)) = rails.remove(&index) {
        if session.attached && !session.direct_only {
            session.combined_projects = Some(crate::server::chrome_ui::CombinedProjectsState::new(
                crate::server::messages::normalize_combined_projects(view),
                theme,
            ));
            session.combined_project_scroll = scroll;
        }
    }
}

#[derive(Serialize, Deserialize)]
enum ViewportCheckpoint {
    Waiting(Duration),
    Stalled,
}

impl ViewportCheckpoint {
    fn capture(state: ViewportDelivery, now: Instant) -> Option<Self> {
        match state {
            ViewportDelivery::Ready => None,
            ViewportDelivery::Waiting(due) => {
                Some(Self::Waiting(due.saturating_duration_since(now)))
            }
            ViewportDelivery::Stalled => Some(Self::Stalled),
        }
    }

    fn restore(self, session: &mut ClientSession, now: Instant) -> io::Result<()> {
        if !session.attached || session.out_offset >= session.outbuf.len() {
            return Err(invalid("blocked viewport has no pending delivery"));
        }
        session.viewport_delivery = match self {
            Self::Stalled => ViewportDelivery::Stalled,
            Self::Waiting(delay) if delay <= VIEWPORT_WRITE_TIMEOUT => {
                ViewportDelivery::Waiting(now + delay)
            }
            Self::Waiting(_) => return Err(invalid("viewport wait exceeds delivery bound")),
        };
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct PaneHeader {
    id: PaneId,
    shell: i32,
    foreground: Option<i32>,
    watch: Option<i32>,
    approval: Option<crate::providers::Approval>,
}

const MAX_TRANSFER: usize = 512 * 1024 * 1024;
const MAX_PANES: usize = 4096;

pub(super) fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "Workspace handoff exceeded its preparation deadline",
            )
        })
}

// Each syscall uses what is left of one total transfer budget. A peer making
// slow partial progress cannot restart the timeout indefinitely.
struct TimedChannel<'a> {
    channel: &'a UnixStream,
    deadline: Instant,
}

impl Read for TimedChannel<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.channel
            .set_read_timeout(Some(remaining(self.deadline)?))?;
        self.channel.read(bytes)
    }
}

impl Write for TimedChannel<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.channel
            .set_write_timeout(Some(remaining(self.deadline)?))?;
        self.channel.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Older sources finish streaming before reading the candidate's vote. Keep
/// their writes flowing after a rejection so EPIPE cannot mask its reason.
pub(super) fn write_rejection(
    channel: &UnixStream,
    reason: &str,
    deadline: Instant,
) -> io::Result<()> {
    let mut wire = TimedChannel { channel, deadline };
    wire.write_all(b"E")?;
    write_checkpoint(&mut wire, &reason.as_bytes()[..reason.len().min(4096)])
}

pub(super) fn drain_rejected_offer(channel: &UnixStream, deadline: Instant) -> io::Result<()> {
    let mut wire = TimedChannel { channel, deadline };
    // The source closes its private socket on rollback. Plain reads discard
    // ancillary descriptors without installing them in the rejected process.
    io::copy(&mut wire, &mut io::sink())?;
    Ok(())
}

// The candidate may already have declined while an older-style streaming
// export is still writing. Prefer its queued rejection to a transport errno.
// Keep the write side open so our own EOF cannot manufacture a refusal.
pub(super) fn failed_export(
    channel: &UnixStream,
    cause: io::Error,
    deadline: Instant,
) -> io::Error {
    if cause.raw_os_error().is_none() {
        return cause;
    }
    let mut wire = TimedChannel {
        channel,
        deadline: deadline.min(Instant::now() + Duration::from_millis(250)),
    };
    let mut vote = [0];
    if wire.read_exact(&mut vote).is_ok() && vote == *b"E" {
        if let Ok(reason) = read_checkpoint_limited(&mut wire, 4096) {
            return io::Error::other(String::from_utf8_lossy(&reason).into_owned());
        }
    }
    io::Error::new(
        cause.kind(),
        format!("The running server could not transfer its live Workspace handles: {cause}"),
    )
}

struct Frames<'a> {
    wire: TimedChannel<'a>,
    remaining: usize,
}

impl Frames<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| invalid("Workspace exceeds handoff size limit"))?;
        write_checkpoint(&mut self.wire, bytes)
    }
    fn read(&mut self) -> io::Result<Vec<u8>> {
        let bytes = read_checkpoint_limited(&mut self.wire, self.remaining)?;
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| invalid("Workspace exceeds handoff size limit"))?;
        Ok(bytes)
    }
    fn send(&self, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
        send_descriptors_before(self.wire.channel, fds, self.wire.deadline)
    }
    fn receive<const N: usize>(&self) -> io::Result<[OwnedFd; N]> {
        self.wire
            .channel
            .set_read_timeout(Some(remaining(self.wire.deadline)?))?;
        receive_descriptors(self.wire.channel)
    }
}

fn codec() -> impl Options {
    bincode::DefaultOptions::new().with_limit(MAX_CHECKPOINT as u64)
}

pub(super) fn export(
    server: &Server,
    ch: &UnixStream,
    control: HandoffControlState,
    requester: mio::Token,
    deadline: Instant,
) -> io::Result<()> {
    let mut frames = Frames {
        wire: TimedChannel {
            channel: ch,
            deadline,
        },
        remaining: MAX_TRANSFER,
    };
    let model = WorkspaceModel::capture(server)?;
    let layout = WorkspaceLayout::capture(server);
    layout.validate(server.panes.keys().copied(), server.overwatch_chat_pane())?;
    let listeners = control.listeners;
    let mut clients: Vec<_> = server.clients.iter().collect();
    clients.sort_unstable_by_key(|(token, _)| token.0);
    let requester = clients
        .iter()
        .position(|(token, _)| **token == requester)
        .ok_or_else(|| invalid("upgrade requester disconnected"))?;
    if server.panes.len() > MAX_PANES {
        return Err(invalid("too many Panes for live transfer"));
    }
    let file = File::from(server.listener.as_fd().try_clone_to_owned()?);

    let now = Instant::now();
    let header = Header {
        workspace: server.name.clone(),
        sequence: server.log.current_sequence(),
        attach_bound_path: server
            .listener
            .local_addr()?
            .as_pathname()
            .ok_or_else(|| invalid("unnamed attach listener"))?
            .to_owned(),
        attach: ListenerId {
            path: server.socket_identity,
            socket: crate::control_api::socket_file_identity(&file)?,
        },
        control: (&listeners.control).into(),
        inbox: (&listeners.inbox).into(),
        manager: listeners.manager.as_ref().map(Into::into),
        tracked_listeners: !server.dev_servers.is_empty(),
        retries_rights: true,
        panes: server.panes.len(),
        clients: clients.len(),
        requester,
        inbox_requests: clients
            .iter()
            .enumerate()
            .filter_map(|(i, (_, c))| {
                (c.attached && c.inbox_reader && !c.direct_only && c.inbox_request != 0)
                    .then_some((i, c.inbox_request))
            })
            .collect(),
        unfocused_clients: clients
            .iter()
            .enumerate()
            .filter_map(|(i, (_, c))| c.terminal_unfocused.then_some(i))
            .collect(),
        combined_rails: clients
            .iter()
            .enumerate()
            .filter(|(_, (_, c))| c.attached && !c.direct_only)
            .filter_map(|(i, (_, c))| {
                c.combined_projects
                    .as_ref()
                    .map(|rail| (i, (rail.view.clone(), c.combined_project_scroll)))
            })
            .collect(),
        blocked_viewports: clients
            .iter()
            .enumerate()
            .filter(|(_, (_, c))| c.attached)
            .filter_map(|(i, (_, c))| {
                ViewportCheckpoint::capture(c.viewport_delivery, now).map(|v| (i, v))
            })
            .collect(),
    };
    frames.write(&serde_json::to_vec(&header)?)?;
    let [socket_claim, state_claim] = server
        .workspace_lock
        .as_ref()
        .ok_or_else(|| invalid("source has no Workspace claim"))?
        .handoff_fds();
    frames.send(&[
        file.as_fd(),
        socket_claim.as_fd(),
        state_claim.as_fd(),
        listeners.control.file.as_fd(),
        listeners.inbox.file.as_fd(),
    ])?;
    if let Some(manager) = &listeners.manager {
        frames.send(&[manager.file.as_fd()])?;
    }
    frames.write(&control.inbox)?;
    frames.write(&control.native_sessions)?;
    frames.write(&serde_json::to_vec(&layout)?)?;
    let model = if header.tracked_listeners {
        codec().serialize(&(&model, &server.dev_servers))
    } else {
        codec().serialize(&model)
    };
    frames.write(&model.map_err(io::Error::other)?)?;
    for (&id, pane) in &server.panes {
        let pid = pane
            .pty
            .child_pid()
            .ok_or_else(|| invalid("childless recovery Pane"))? as i32;
        let watch = server
            .pane_watches
            .get(&id)
            .and_then(|t| server.process_watches.get(t))
            .map(|(_, w)| w.pid);
        let approval = pane
            .agent
            .as_ref()
            .and_then(|a| crate::providers::permission_approval(&a.id, &pane.term));
        let info = PaneHeader {
            id,
            shell: pid,
            foreground: pane.pty.foreground_process_group(),
            watch,
            approval,
        };
        frames.write(&serde_json::to_vec(&info)?)?;
        frames.write(&serde_json::to_vec(&pane.state)?)?;
        let terminal = pane.term.live_checkpoint().map_err(|e| {
            io::Error::new(e.kind(), format!("Pane {} terminal checkpoint: {e}", id.0))
        })?;
        frames.write(&terminal)?;
        // SAFETY: pane.pty owns the master throughout this send.
        frames.send(&[unsafe { std::os::fd::BorrowedFd::borrow_raw(pane.pty.raw_fd()) }])?;
    }
    for (_, client) in clients {
        client.session.validate()?;
        frames.write(
            &codec()
                .serialize(&client.session)
                .map_err(io::Error::other)?,
        )?;
        frames.send(&[client.stream.as_fd()])?;
    }
    Ok(())
}

// The imported PTY, its shell watch and its foreground watch can cost
// three descriptors per Pane. The runtime and inherited listeners need
// headroom too. Raise only this candidate's soft limit, never the hard limit.
// Cold restore runs the same preflight before it materializes saved Panes.
pub(in crate::server) fn reserve_descriptors(panes: usize, clients: usize) -> io::Result<()> {
    reserve_slots(panes, clients, false)
}

// During handoff the verifier, listeners, watchers and inherited handles may
// already occupy most of the soft limit independently of the live Pane count.
// Inspect the real table only during this explicit operation.
pub(super) fn reserve_handoff_slots(panes: usize, clients: usize) -> io::Result<()> {
    reserve_slots(panes, clients, true)
}

fn reserve_slots(panes: usize, clients: usize, include_open: bool) -> io::Result<()> {
    let mut limits = std::mem::MaybeUninit::uninit();
    // SAFETY: getrlimit initializes limits on success.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, limits.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut limits = unsafe { limits.assume_init() };
    let open = if include_open {
        match std::fs::read_dir("/dev/fd") {
            Ok(entries) => entries.count() as libc::rlim_t,
            Err(e) if e.raw_os_error() == Some(libc::EMFILE) => limits.rlim_cur,
            Err(_) => 0,
        }
    } else {
        0
    };
    let needed = panes
        .saturating_mul(3)
        .saturating_add(clients)
        .saturating_add(64);
    let wanted = open.saturating_add(needed as libc::rlim_t);
    let target = wanted.min(limits.rlim_max);
    #[cfg(target_os = "macos")]
    let target = {
        // Darwin can report an infinite hard limit but reject a soft limit
        // above this system ceiling.
        let mut ceiling: libc::c_int = 0;
        let mut size = std::mem::size_of_val(&ceiling);
        if unsafe {
            libc::sysctlbyname(
                c"kern.maxfilesperproc".as_ptr(),
                (&mut ceiling as *mut libc::c_int).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } == 0
            && ceiling > 0
        {
            target.min(ceiling as libc::rlim_t)
        } else {
            target
        }
    };
    let mut effective = limits.rlim_cur;
    if target > effective {
        limits.rlim_cur = target;
        // A conservative estimate can exceed policy even when the transfer
        // fits. Only the minimum below can reject a valid handoff header.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limits) } == 0 {
            effective = target;
        }
    }
    if include_open && panes != 0 && wanted > effective {
        // Count only occupied slots below the effective ceiling. A caller
        // can inherit high-numbered open files before lowering its limit.
        let used = match std::fs::read_dir("/dev/fd") {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .filter_map(|e| e.file_name().to_str()?.parse::<libc::rlim_t>().ok())
                .filter(|fd| *fd < effective)
                .count()
                .saturating_sub(1) as libc::rlim_t,
            Err(e) if e.raw_os_error() == Some(libc::EMFILE) => effective,
            Err(_) => 0,
        };
        // Each pane, client and the five bootstrap handles stays open
        // through the vote. Watchers and optional listeners can need more.
        let minimum = panes.saturating_add(clients).saturating_add(5) as libc::rlim_t;
        if minimum > effective.saturating_sub(used) {
            return Err(io::Error::other(format!(
                "The replacement cannot keep all {panes} terminal handles and {clients} client connections open within its file descriptor limit of {effective}. The original server keeps the Workspace."
            )));
        }
    }
    Ok(())
}

struct RawPane {
    info: Vec<u8>,
    state: Vec<u8>,
    checkpoint: Vec<u8>,
    master: OwnedFd,
}

impl RawPane {
    fn read(frames: &mut Frames<'_>) -> io::Result<Self> {
        let info = frames.read()?;
        let state = frames.read()?;
        let checkpoint = frames.read()?;
        let [master] = frames.receive()?;
        Ok(Self {
            info,
            state,
            checkpoint,
            master,
        })
    }
}

// Read ahead only for old senders. If the installer is ready it gets each
// record immediately. While it builds the runtime or decodes a grid, drain
// up to 2 MiB plus the current record, with an additional cap on open PTYs.
// The channel has no internal queue. There is no worker after the update.
fn with_panes<T>(
    frames: &mut Frames<'_>,
    count: usize,
    legacy: bool,
    decline: &mut impl FnMut(&io::Error),
    install: impl FnOnce(&mut dyn Iterator<Item = io::Result<RawPane>>) -> io::Result<T>,
) -> io::Result<T> {
    use std::sync::mpsc::{sync_channel, TrySendError};
    if !legacy {
        return install(&mut (0..count).map(|_| RawPane::read(frames)));
    }
    std::thread::scope(|scope| {
        let (tx, rx) = sync_channel(0);
        let reader = std::thread::Builder::new()
            .name("handoff-reader".into())
            .spawn_scoped(scope, move || {
                let mut batch = Vec::new();
                let mut bytes = 0;
                for index in 0..count {
                    let pane = RawPane::read(frames);
                    if let Ok(p) = &pane {
                        bytes += p.info.len() + p.state.len() + p.checkpoint.len();
                    }
                    let failed = pane.is_err();
                    batch.push(pane);
                    match tx.try_send(batch) {
                        Ok(()) => {}
                        Err(TrySendError::Full(pending)) => {
                            if !failed
                                && index + 1 < count
                                && bytes < 2 * 1024 * 1024
                                && pending.len() < 32
                            {
                                batch = pending;
                                continue;
                            }
                            if tx.send(pending).is_err() {
                                break;
                            }
                        }
                        Err(TrySendError::Disconnected(_)) => break,
                    }
                    if failed {
                        break;
                    }
                    batch = Vec::new();
                    bytes = 0;
                }
            })?;
        let result = install(&mut rx.iter().flatten());
        if let Err(error) = &result {
            // A stalled peer can read our refusal immediately, even while the
            // reader is waiting for the rest of a partially sent Pane.
            decline(error);
        }
        drop(rx);
        reader
            .join()
            .map_err(|_| io::Error::other("Workspace handoff reader stopped"))?;
        result
    })
}

pub(super) fn receive(
    socket: &Path,
    workspace: &str,
    ch: &UnixStream,
    decline: &mut impl FnMut(&io::Error),
) -> io::Result<(Server, mio::Poll, mio::Token)> {
    use std::os::unix::net::UnixStream as StdStream;
    let mut frames = Frames {
        wire: TimedChannel {
            channel: ch,
            deadline: Instant::now() + super::activation::TIMEOUT,
        },
        remaining: MAX_TRANSFER,
    };
    let mut h: Header = serde_json::from_slice(&frames.read()?)?;
    if h.workspace != workspace
        || h.panes == 0
        || h.panes > MAX_PANES
        || h.blocked_viewports.keys().any(|i| *i >= h.clients)
        || h.unfocused_clients.iter().any(|i| *i >= h.clients)
        || h.inbox_requests.keys().any(|i| *i >= h.clients)
        || h.clients > MAX_CLIENTS
        || h.requester >= h.clients
    {
        return Err(invalid("invalid transfer scope or resource count"));
    }
    reserve_handoff_slots(h.panes, h.clients)?;
    let [listen, socket_claim, state_claim, public, inbox] = frames.receive()?;
    let claim = crate::server::WorkspaceLock::prepare_inherited(
        socket,
        workspace,
        socket_claim.into(),
        state_claim.into(),
    )?;
    let attach = h.attach.adopt(listen);
    if h.attach_bound_path.parent() != socket.parent() {
        return Err(invalid(
            "attach listener belongs to a different runtime directory",
        ));
    }
    let public_listener =
        crate::control_api::Listener::check_descriptor(socket, &h.attach_bound_path, &attach)?;
    let listener = mio::net::UnixListener::from_std(public_listener);
    let manager = h
        .manager
        .map(|id| -> io::Result<_> {
            let [fd] = frames.receive()?;
            Ok(id.adopt(fd))
        })
        .transpose()?;
    let controls = HandoffControlState {
        listeners: HandoffControlListeners {
            control: h.control.adopt(public),
            manager,
            inbox: h.inbox.adopt(inbox),
        },
        inbox: frames.read()?.into(),
        native_sessions: frames.read()?.into(),
    };
    let layout: WorkspaceLayout = serde_json::from_slice(&frames.read()?)?;
    let model_frame = frames.read()?;
    let (mut server, poll, tracked) =
        with_panes(&mut frames, h.panes, !h.retries_rights, decline, |panes| {
            let (model, tracked): (WorkspaceModel, _) = if h.tracked_listeners {
                codec().deserialize(&model_frame)
            } else {
                codec()
                    .deserialize(&model_frame)
                    .map(|m| (m, std::collections::HashMap::new()))
            }
            .map_err(io::Error::other)?;
            drop(model_frame);
            let writer = crate::eventlog::EventLog::resume_at(workspace, h.sequence)?;
            let bound = BoundWorkspace {
                control_handoff: Some((controls, writer)),
                listener,
                identity: attach.identity,
                claim,
            };
            let (mut server, poll) =
                Server::from_bound_workspace(socket, workspace, "", (1, 1), bound, false)?;
            model.install(&mut server)?;
            let mut shells = std::collections::HashSet::new();
            for pane in panes {
                let RawPane {
                    info,
                    state,
                    checkpoint,
                    master,
                } = pane?;
                let info: PaneHeader = serde_json::from_slice(&info)?;
                let state: PaneState = serde_json::from_slice(&state)?;
                let terminal = Terminal::from_live_checkpoint(&checkpoint)?;
                drop(checkpoint);
                let pty = PtyProcess::from_handoff(master, info.shell)?;
                if server.panes.contains_key(&info.id)
                    || !shells.insert(info.shell)
                    || pty.foreground_process_group() != info.foreground
                    || info.watch.is_some_and(|pid| Some(pid) != info.foreground)
                    || info.approval
                        != state
                            .agent
                            .as_ref()
                            .and_then(|a| crate::providers::permission_approval(&a.id, &terminal))
                {
                    return Err(invalid("Pane identity or recognized prompt changed"));
                }
                if let Some(file) = state.editor_file.clone() {
                    server.editor_panes.insert(file, info.id);
                }
                server.register_pane(poll.registry(), info.id, pty, terminal, state)?;
                if let Some(pid) = info.watch {
                    server.register_process_watch(poll.registry(), info.id, pid);
                    if !server.pane_watches.contains_key(&info.id) {
                        return Err(invalid("could not restore foreground exit watch"));
                    }
                }
            }
            Ok((server, poll, tracked))
        })?;
    server.dev_servers = tracked;
    if server
        .dev_servers
        .iter()
        .any(|((pane, _), entry)| !server.panes.contains_key(pane) || entry.stopping)
    {
        return Err(invalid("invalid tracked development server"));
    }
    layout.install(&mut server)?;
    // The first post-upgrade change may repaint just one attachment. Rebuild
    // the shared markers before registering viewers, without acknowledging them.
    server.sync_attention(false);
    let mut requester = None;
    for i in 0..h.clients {
        let mut session: ClientSession = codec()
            .deserialize(&frames.read()?)
            .map_err(io::Error::other)?;
        session.terminal_unfocused = h.unfocused_clients.remove(&i);
        restore_inbox_request(&mut h.inbox_requests, i, &mut session)?;
        if let Some(checkpoint) = h.blocked_viewports.remove(&i) {
            checkpoint.restore(&mut session, Instant::now())?;
        }
        restore_combined_rail(&mut h.combined_rails, i, &mut session, &server.config.theme);
        let [fd] = frames.receive()?;
        let peer = StdStream::from(fd);
        peer.peer_addr()?;
        if peer.local_addr()?.as_pathname() != Some(&h.attach_bound_path) {
            return Err(invalid("client stream belongs to a different Workspace"));
        }
        let token = server.register_client(
            poll.registry(),
            mio::net::UnixStream::from_std(peer),
            session,
        )?;
        if i == h.requester {
            requester = Some(token);
        }
    }
    Ok((
        server,
        poll,
        requester.ok_or_else(|| invalid("missing upgrade requester"))?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_rejection_survives_a_sender_transport_error() {
        let (sender, candidate) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        write_rejection(&candidate, "insufficient handle capacity", deadline).unwrap();
        let error = failed_export(
            &sender,
            io::Error::from_raw_os_error(libc::EINVAL),
            deadline,
        );
        assert_eq!(error.to_string(), "insufficient handle capacity");
    }

    #[test]
    fn legacy_reader_drains_multiple_large_panes_during_runtime_setup() {
        let (mut source, mut candidate) = UnixStream::pair().unwrap();
        nix::sys::socket::setsockopt(&source, nix::sys::socket::sockopt::SndBuf, &8192).unwrap();
        let (done, complete) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            let f = File::open("/dev/null").unwrap();
            for byte in 0..6u8 {
                write_checkpoint(&source, b"{}").unwrap();
                write_checkpoint(&source, b"{}").unwrap();
                write_checkpoint(&source, &vec![byte; 256 * 1024]).unwrap();
                send_descriptors(&source, &[f.as_fd()]).unwrap();
            }
            done.send(()).unwrap();
            // A real source keeps its socket and queued rights alive until the vote.
            source
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut vote = [0];
            source.read_exact(&mut vote).unwrap();
            assert_eq!(vote, *b"R");
        });
        let mut frames = Frames {
            wire: TimedChannel {
                channel: &candidate,
                deadline: Instant::now() + Duration::from_secs(5),
            },
            remaining: MAX_TRANSFER,
        };
        with_panes(
            &mut frames,
            6,
            true,
            &mut |err| eprintln!("legacy reader rejected transfer: {err}"),
            |panes| {
                complete
                    .recv_timeout(Duration::from_secs(3))
                    .expect("reader stalled during setup");
                let mut received = Vec::new();
                for pane in panes {
                    let pane = pane?;
                    received.push(pane.checkpoint[0]);
                }
                assert_eq!(received, [0, 1, 2, 3, 4, 5]);
                Ok(())
            },
        )
        .unwrap();
        candidate.write_all(b"R").unwrap();
        writer.join().unwrap();
    }

    #[test]
    fn legacy_setup_failure_votes_before_joining_a_stalled_reader() {
        let (mut source, candidate) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let writer = std::thread::spawn(move || {
            write_checkpoint(&source, b"{}").unwrap();
            source
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut vote = [0];
            source.read_exact(&mut vote).unwrap();
            assert_eq!(vote, *b"E");
            assert_eq!(read_checkpoint(&source).unwrap(), b"fixture import refusal");
        });
        let mut frames = Frames {
            wire: TimedChannel {
                channel: &candidate,
                deadline,
            },
            remaining: MAX_TRANSFER,
        };
        let mut decline =
            |e: &io::Error| write_rejection(&candidate, &e.to_string(), deadline).unwrap();
        let failed: io::Result<()> = with_panes(&mut frames, 1, true, &mut decline, |_| {
            Err(io::Error::other("fixture import refusal"))
        });
        assert!(failed.is_err());
        writer.join().unwrap();
    }

    #[test]
    fn pending_update_connection_resumes_when_descriptor_capacity_returns() {
        use crate::server::reaper::common;
        const MARK: &str = "UNITERM_TEST_FULL_ACCEPT";
        let Ok(mode) = std::env::var(MARK) else {
            for mode in ["elastic", "fixed"] {
                let status = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "server::handoff::transfer::tests::pending_update_connection_resumes_when_descriptor_capacity_returns"])
                    .env(MARK, mode).status().unwrap();
                assert!(status.success());
            }
            return;
        };
        common::isolate_state();
        let name = common::unique_workspace_name();
        let dir = common::temp_dir("capaccept");
        let socket = dir.join(format!("{name}.sock"));
        let (mut server, poll) = Server::bind(&socket, "/bin/sh", &[], 80, 24).unwrap();
        // Isolate this listener's exact EMFILE boundary from transient
        // descriptors used and released by the background runtime.
        let _requests = server.agents.capture_requests();
        let _first = UnixStream::connect(&socket).unwrap();
        server.on_accept(poll.registry());
        let first = *server.clients.keys().next().unwrap();
        let mut pending = UnixStream::connect(&socket).unwrap();
        pending
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        // Keep a second request pending to exercise the original blocked-edge
        // case after the maintenance request has consumed its reserve.
        let _next = (mode == "fixed").then(|| UnixStream::connect(&socket).unwrap());
        let requester = mio::Token(server.next_token);
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: this test owns the disposable process and both sockets.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        limit.rlim_cur = 96;
        if mode == "fixed" {
            limit.rlim_max = limit.rlim_cur;
        }
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        let mut held = Vec::new();
        while let Ok(f) = File::open("/dev/null") {
            held.push(f);
        }
        server.on_accept(poll.registry());
        if mode == "fixed" {
            // The reserved descriptor admits maintenance before any existing
            // client or terminal is closed, even at the fixed hard limit.
            assert_eq!(server.clients.len(), 2);
            assert!(server.accept_reserve.is_none());
            let blocked = server.accept_blocked_at.unwrap();
            server.remove_client(poll.registry(), first);
            assert!(server.descriptor_usage() < blocked);
            assert!(server.accept_reserve.is_some());
            server.on_accept(poll.registry());
            assert_eq!(server.clients.len(), 2);
        }
        assert_eq!(server.clients.len(), 2);
        // After the backlog drains, a full table must not repeatedly schedule
        // the listener. Only a client waiting for its first frame has a timer.
        assert!(server.accept_blocked_at.is_none());
        pending
            .write_all(&uniterm_proto::encode_frame(
                &uniterm_proto::ClientMessage::PaneList,
            ))
            .unwrap();
        server.on_client(poll.registry(), requester, true, false);
        let mut decoder = uniterm_proto::FrameDecoder::new();
        let mut bytes = [0; 4096];
        loop {
            let count = pending.read(&mut bytes).unwrap();
            assert_ne!(count, 0);
            decoder.push(&bytes[..count]);
            if let Some(uniterm_proto::ServerMessage::Panes { workspace, panes }) =
                decoder.decode().unwrap()
            {
                assert_eq!(workspace, name);
                assert_eq!(panes.len(), 1);
                break;
            }
        }
        assert!(server.clients[&requester].first_request_deadline.is_none());
        if mode == "fixed" {
            let idle = *server
                .clients
                .keys()
                .find(|token| **token != requester)
                .unwrap();
            let client = server.clients.get_mut(&idle).unwrap();
            assert!(client.first_request_deadline.is_some());
            client.first_request_deadline = Some(Instant::now());
            let mut expired = Vec::new();
            server.client_deadlines(&mut expired);
            assert_eq!(expired, [idle]);
            server.on_client(poll.registry(), idle, true, false);
            assert!(server.accept_reserve.is_some());
            assert!(server.clients.contains_key(&requester));
            assert!(server.client_deadlines(&mut Vec::new()).0.is_none());
        }
        drop(held);
    }

    #[test]
    fn saturated_incumbent_can_stage_without_closing_any_live_handle() {
        const NAME: &str = "server::handoff::transfer::tests::saturated_incumbent_can_stage_without_closing_any_live_handle";
        const MARK: &str = "UNITERM_TEST_FULL_UPGRADE_SOURCE";
        if std::env::var_os(MARK).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME])
                .env(MARK, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: only this disposable test process changes its limit.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) },
            0
        );
        assert!(limits.rlim_max >= 128);
        limits.rlim_cur = 64;
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limits) }, 0);
        let mut live = Vec::new();
        loop {
            match File::open("/dev/null") {
                Ok(f) => live.push(f),
                Err(e) => {
                    assert_eq!(e.raw_os_error(), Some(libc::EMFILE));
                    break;
                }
            }
        }
        assert_eq!(
            UnixStream::pair().unwrap_err().raw_os_error(),
            Some(libc::EMFILE)
        );
        super::super::register_launcher(|_, _, _| Ok(None));
        assert!(super::super::stage("fixture", "v1.0.0").unwrap().is_none());
        assert!(live.iter().all(|f| f.metadata().is_ok()));
    }

    #[test]
    fn combined_rail_survives_handoff_and_older_headers_omit_it() {
        let listener = serde_json::json!({"path":[1,2], "socket":[3,4]});
        let legacy = serde_json::json!({
            "workspace":"test", "sequence":0, "attach":listener, "attach_bound_path":"/tmp/test.sock",
            "control":listener, "manager":null, "inbox":listener, "panes":1, "clients":2, "requester":0
        });
        let mut header: Header = serde_json::from_value(legacy).unwrap();
        assert!(header.combined_rails.is_empty());
        // Without a rail the header is byte-compatible with older receivers.
        assert!(!serde_json::to_string(&header)
            .unwrap()
            .contains("combined_rails"));
        let badge = |label: &str, local| uniterm_proto::CombinedServerBadge {
            label: label.into(),
            icon: None,
            color: Some("not-a-color".into()),
            local,
        };
        let view = uniterm_proto::CombinedProjectsView {
            current: badge("Local", true),
            before: Vec::new(),
            after: vec![uniterm_proto::CombinedProjectEntry {
                source: uniterm_proto::CombinedProjectSource::Remote {
                    profile_id: 1,
                    workspace: "default".into(),
                },
                project: uniterm_core::ProjectId(1),
                name: "ker\u{1b}nel".into(),
                detail: "/srv/kernel".into(),
                attention: 0,
                badge: badge("Build", false),
            }],
        };
        header.combined_rails.insert(0, (view.clone(), 3));
        header.combined_rails.insert(1, (view, 0));
        let mut header: Header =
            serde_json::from_slice(&serde_json::to_vec(&header).unwrap()).unwrap();
        let theme = uniterm_core::Theme::dark();
        let mut session = ClientSession {
            attached: true,
            ..Default::default()
        };
        restore_combined_rail(&mut header.combined_rails, 0, &mut session, &theme);
        let rail = session.combined_projects.as_ref().unwrap();
        assert_eq!(session.combined_project_scroll, 3);
        // The checkpoint passed the live message's sanitizing again.
        assert_eq!(rail.view.after[0].name, "kernel");
        assert_eq!(rail.view.after[0].badge.color, None);
        // A direct Pane attachment has no rail to restore.
        let mut direct = ClientSession::default();
        restore_combined_rail(&mut header.combined_rails, 1, &mut direct, &theme);
        assert!(direct.combined_projects.is_none());
        assert!(header.combined_rails.is_empty());
    }

    #[test]
    fn viewport_handoff_preserves_delivery_and_accepts_older_headers() {
        let listener = serde_json::json!({"path":[1,2], "socket":[3,4]});
        let legacy = serde_json::json!({
            "workspace":"test", "sequence":0, "attach":listener, "attach_bound_path":"/tmp/test.sock",
            "control":listener, "manager":null, "inbox":listener, "panes":1, "clients":3, "requester":0
        });
        let mut header: Header = serde_json::from_value(legacy).unwrap();
        assert!(header.blocked_viewports.is_empty());
        assert!(header.unfocused_clients.is_empty());
        header.unfocused_clients.insert(1);
        let now = Instant::now();
        let states = [
            ViewportDelivery::Ready,
            ViewportDelivery::Waiting(now + Duration::from_secs(7)),
            ViewportDelivery::Stalled,
        ];
        for (i, state) in states.into_iter().enumerate() {
            if let Some(value) = ViewportCheckpoint::capture(state, now) {
                header.blocked_viewports.insert(i, value);
            }
        }
        let header: Header = serde_json::from_slice(&serde_json::to_vec(&header).unwrap()).unwrap();
        assert_eq!(header.blocked_viewports.len(), 2);
        assert_eq!(header.unfocused_clients, BTreeSet::from([1]));
        let mut session = ClientSession {
            attached: true,
            outbuf: vec![1, 2],
            out_offset: 1,
            ..Default::default()
        };
        for (i, checkpoint) in header.blocked_viewports {
            checkpoint.restore(&mut session, now).unwrap();
            assert!(session.viewport_delivery == states[i]);
        }
        assert!(
            ViewportCheckpoint::Waiting(VIEWPORT_WRITE_TIMEOUT + Duration::from_secs(1))
                .restore(&mut session, now)
                .is_err()
        );
        session.out_offset = session.outbuf.len();
        assert!(ViewportCheckpoint::Stalled
            .restore(&mut session, now)
            .is_err());
    }

    #[test]
    fn inbox_handoff_rearms_the_attached_generation_and_accepts_legacy_headers() {
        use crate::server::reaper::common;
        use std::io::Read;
        use uniterm_proto::{encode_frame, ServerMessage, INBOX_LIVE_REQUEST};

        common::isolate_state();
        let name = common::unique_workspace_name();
        let dir = common::temp_dir("handoff-inbox");
        let socket = dir.join(format!("{name}.sock"));
        let (mut server, poll) = Server::bind(&socket, "/bin/sh", &[], 80, 24).unwrap();
        let listener = serde_json::json!({"path":[1,2], "socket":[3,4]});
        let old = serde_json::json!({
            "workspace": name, "sequence":0, "attach":listener, "attach_bound_path":socket,
            "control":listener, "manager":null, "inbox":listener, "panes":1, "clients":3, "requester":0
        });
        let mut header: Header = serde_json::from_value(old).unwrap();
        assert!(header.inbox_requests.is_empty());
        header.inbox_requests.insert(1, 73);
        header.inbox_requests.insert(2, INBOX_LIVE_REQUEST | 92);
        let mut header: Header =
            serde_json::from_slice(&serde_json::to_vec(&header).unwrap()).unwrap();

        let mut peers = Vec::new();
        for (index, expected) in [0, 73, INBOX_LIVE_REQUEST | 92].into_iter().enumerate() {
            let source = ClientSession {
                attached: true,
                inbox_reader: true,
                inbox_request: expected,
                ..Default::default()
            };
            let mut restored = codec()
                .deserialize::<ClientSession>(&codec().serialize(&source).unwrap())
                .unwrap();
            assert_eq!(
                restored.inbox_request, 0,
                "the binary format remains compatible"
            );
            restore_inbox_request(&mut header.inbox_requests, index, &mut restored).unwrap();
            let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
            stream.set_nonblocking(true).unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            server
                .register_client(
                    poll.registry(),
                    mio::net::UnixStream::from_std(stream),
                    restored,
                )
                .unwrap();
            peers.push((peer, expected));
        }
        server.rearm_inbox_readers(poll.registry());
        for (mut peer, request) in peers {
            let frame = encode_frame(&ServerMessage::InboxProjects {
                request,
                active: server.active_project,
                projects: server
                    .projects
                    .iter()
                    .map(|p| (p.id, p.name.clone()))
                    .collect(),
            });
            let mut actual = vec![0; frame.len()];
            peer.read_exact(&mut actual).unwrap();
            assert_eq!(actual, frame);
        }
        header.inbox_requests.insert(0, 1);
        assert!(restore_inbox_request(
            &mut header.inbox_requests,
            0,
            &mut ClientSession::default()
        )
        .is_err());
    }

    #[test]
    fn exhausted_transfer_budget_rejects_the_next_frame_and_descriptor() {
        let (local, _peer) = UnixStream::pair().unwrap();
        let mut frames = Frames {
            wire: TimedChannel {
                channel: &local,
                deadline: Instant::now(),
            },
            remaining: MAX_TRANSFER,
        };
        assert_eq!(
            frames.write(b"state").unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(
            frames.receive::<1>().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}
