//! Native ConPTY Workspaces. The IOCP-backed mio loop owns the grid, damage
//! renderer and named pipe attachments. ConPTY exposes blocking byte streams,
//! so bounded worker queues bridge those handles without polling the process.
mod launch;
mod pipe;
pub use launch::DetachedServer;
pub use pipe::{
    connect, list_projects, list_workspaces, project, wait_for_existing, wait_for_launch,
    wait_for_server, workspace_name_hints, Pipe,
};

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use crate::{windows_screen::Screen, Terminal};
use crossbeam_channel::{bounded, Receiver, Sender};
use mio::windows::NamedPipe;
use mio::{Events, Interest, Poll, Registry, Token, Waker};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize};
use uniterm_proto::{ClientMessage, FrameDecoder, PaneId, ProjectId, ProjectInfo, ServerMessage};

const PTY: Token = Token(0);
const PROJECT: ProjectId = ProjectId(1);
const PANE: PaneId = PaneId(1);

fn system_powershell() -> io::Result<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = vec![0; 260];
    loop {
        // SAFETY: the system call receives a writable buffer of this exact size.
        let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if n < buf.len() {
            return Ok(
                std::path::PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]))
                    .join(r"WindowsPowerShell\v1.0\powershell.exe"),
            );
        }
        buf.resize(n, 0);
    }
}

const CHUNK_BYTES: usize = 16 * 1024;
const MAX_INPUT_BYTES: usize = 8 * 1024 * 1024;
type Chunk = Box<[u8; CHUNK_BYTES]>;

enum PtyEvent {
    Output(Chunk, usize),
    ChildExited,
    OutputClosed,
}
struct Console {
    master: Option<Box<dyn MasterPty + Send>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    input: Sender<Vec<u8>>,
    pending_input: Arc<AtomicUsize>,
    output: Receiver<PtyEvent>,
    wake: Arc<Waker>,
    recycled: Sender<Chunk>,
    terminal: Terminal,
}
impl Drop for Console {
    fn drop(&mut self) {
        // Covers errors and startup rollback as well as an explicit Workspace stop.
        self.close();
    }
}

impl Console {
    fn start(workspace: &str, shell: Option<&OsStr>, wake: Arc<Waker>) -> io::Result<Self> {
        let size = PtySize::default();
        let pair = portable_pty::native_pty_system()
            .openpty(size)
            .map_err(io::Error::other)?;
        let mut reader = pair.master.try_clone_reader().map_err(io::Error::other)?;
        let mut writer = pair.master.take_writer().map_err(io::Error::other)?;
        let default_shell;
        let shell = match shell {
            Some(shell) => shell,
            None => {
                default_shell = system_powershell()?;
                default_shell.as_os_str()
            }
        };
        let mut cmd = CommandBuilder::new(shell);
        // A developer shell may have a different PATH and credentials from
        // the registry. Preserve the actual launcher's Windows environment.
        cmd.env_clear();
        for (key, value) in std::env::vars_os() {
            cmd.env(key, value);
        }
        cmd.cwd(std::env::current_dir()?);
        for key in [
            "UNITERM_SOCKET",
            "UNITERM_PANE_ID",
            "UNITERM_INBOX_IDENTITY",
        ] {
            cmd.env_remove(key);
        }
        cmd.env("UNITERM_WINDOWS_WORKSPACE", workspace);
        cmd.env("UNITERM_PANE_ID", PANE.0.to_string());
        let mut child = pair.slave.spawn_command(cmd).map_err(io::Error::other)?;
        drop(pair.slave);
        let killer = child.clone_killer();
        let (send, output) = bounded(32);
        let (input, writes) = bounded::<Vec<u8>>(1024);
        let pending_input = Arc::new(AtomicUsize::new(0));
        let pending_writes = pending_input.clone();
        let (recycled, buffers) = bounded::<Chunk>(32);
        let reader_wake = wake.clone();
        let chunks = send.clone();
        std::thread::spawn(move || {
            let mut buf = Box::new([0; CHUNK_BYTES]);
            loop {
                match reader.read(&mut *buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if chunks.send(PtyEvent::Output(buf, n)).is_err() {
                            break;
                        }
                        let _ = reader_wake.wake();
                        buf = buffers
                            .try_recv()
                            .unwrap_or_else(|_| Box::new([0; CHUNK_BYTES]));
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = chunks.send(PtyEvent::OutputClosed);
            let _ = reader_wake.wake();
        });
        std::thread::spawn(move || {
            for bytes in writes {
                let written = writer.write_all(&bytes);
                pending_writes.fetch_sub(bytes.len(), Ordering::Relaxed);
                if written.is_err() {
                    break;
                }
            }
        });
        let exit_wake = wake.clone();
        std::thread::spawn(move || {
            let _ = child.wait();
            let _ = send.send(PtyEvent::ChildExited);
            let _ = exit_wake.wake();
        });
        Ok(Self {
            master: Some(pair.master),
            killer,
            input,
            pending_input,
            output,
            wake,
            recycled,
            terminal: Terminal::new(size.cols, size.rows),
        })
    }

    fn close(&mut self) {
        if let Some(master) = self.master.take() {
            let _ = self.killer.kill();
            // ClosePseudoConsole may synchronously flush the host's final VT
            // output. Keep the reader and core draining until its EOF event.
            std::thread::spawn(move || drop(master));
        }
    }

    fn resize(&mut self, cols: u16, rows: u16) -> io::Result<bool> {
        let cols = cols.clamp(1, 1024);
        let rows = rows.clamp(1, 512);
        if (cols, rows) == (self.terminal.grid().width(), self.terminal.grid().height()) {
            return Ok(false);
        }
        let Some(master) = &self.master else {
            return Ok(false);
        };
        master
            .resize(PtySize {
                cols,
                rows,
                ..PtySize::default()
            })
            .map_err(io::Error::other)?;
        self.terminal.resize(cols, rows);
        Ok(true)
    }

    fn send(&self, bytes: Vec<u8>) -> bool {
        let len = bytes.len();
        // The core loop is the sole producer. The blocking ConPTY writer only
        // releases reservations, so a whole paste is accepted or rejected.
        if len.saturating_add(self.pending_input.load(Ordering::Relaxed)) > MAX_INPUT_BYTES {
            return false;
        }
        self.pending_input.fetch_add(len, Ordering::Relaxed);
        if self.input.try_send(bytes).is_err() {
            self.pending_input.fetch_sub(len, Ordering::Relaxed);
            return false;
        }
        true
    }

    fn drain(&mut self) -> bool {
        let mut running = true;
        // The queue is bounded. Process one batch and return to named pipes.
        for _ in 0..32 {
            match self.output.try_recv() {
                Ok(PtyEvent::Output(buf, n)) => {
                    self.terminal.feed(&buf[..n]);
                    let _ = self.recycled.try_send(buf);
                }
                Ok(PtyEvent::ChildExited) => self.close(),
                Ok(PtyEvent::OutputClosed) => running = false,
                Err(_) => break,
            }
        }
        // Producers can refill the bounded queue while this turn drains it.
        // Preserve fairness and explicitly re-arm once for remaining real work.
        if !self.output.is_empty() {
            let _ = self.wake.wake();
        }
        let replies = self.terminal.take_responses();
        if !replies.is_empty() {
            self.send(replies);
        }
        // The shell can produce these OSCs while detached. Their associated
        // Unix supervisor/UI surfaces are absent in a native console workspace.
        self.terminal.take_agent_events();
        self.terminal.take_prompt_marks();
        self.terminal.take_clipboard_requests();
        self.terminal.take_nested_input_changes();
        running
    }
}

// Serialize ordinary Uniterm frames directly into the connection queue. The
// render buffer and wire buffer both retain their allocations between frames.
fn append_frame(queue: &mut Vec<u8>, message: &ServerMessage) -> io::Result<()> {
    let start = queue.len();
    let max = uniterm_proto::MAX_SERVER_FRAME as usize + 4;
    queue.extend_from_slice(&[0; 4]);
    bincode::serialize_into(&mut *queue, message).map_err(io::Error::other)?;
    if queue.len() > max {
        return Err(io::Error::other("attachment output backlog exceeded"));
    }
    let length = (queue.len() - start - 4) as u32;
    queue[start..start + 4].copy_from_slice(&length.to_be_bytes());
    Ok(())
}

struct Client {
    pipe: NamedPipe,
    decoder: FrameDecoder,
    screen: Screen,
    viewport: Option<(u16, u16)>,
    keyboard: uniterm_core::keyboard::KeyboardInput,
    exit_receipt: bool,
    detaching: bool,
    baseline: bool,
    pending: Vec<u8>,
    offset: usize,
}

impl Client {
    fn new(pipe: NamedPipe) -> Self {
        Self {
            pipe,
            decoder: FrameDecoder::with_max_frame(uniterm_proto::MAX_CLIENT_FRAME),
            screen: Screen::default(),
            viewport: None,
            keyboard: Default::default(),
            exit_receipt: false,
            detaching: false,
            baseline: false,
            pending: Vec::new(),
            offset: 0,
        }
    }

    fn queue(&mut self, message: ServerMessage) -> io::Result<()> {
        append_frame(&mut self.pending, &message)?;
        self.flush()
    }

    fn flush(&mut self) -> io::Result<()> {
        while self.offset < self.pending.len() {
            match self.pipe.write(&self.pending[self.offset..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => self.offset += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        self.pending.clear();
        self.offset = 0;
        Ok(())
    }

    fn paint(&mut self, terminal: &Terminal) -> io::Result<()> {
        if self.viewport.is_none() {
            return Ok(());
        }
        if !self.pending.is_empty() {
            // Replace superseded screen updates with one authoritative frame on
            // writable readiness. Slow readers cannot hold up other attachments.
            self.baseline = true;
            return Ok(());
        }
        let full = std::mem::take(&mut self.baseline);
        self.render(terminal, full)
    }
    fn render(&mut self, terminal: &Terminal, full: bool) -> io::Result<()> {
        let bytes = self.screen.render(terminal, full);
        if bytes.is_empty() {
            return Ok(());
        }
        let frame = ServerMessage::RenderOps(std::mem::take(bytes));
        append_frame(&mut self.pending, &frame)?;
        if let ServerMessage::RenderOps(reusable) = frame {
            *bytes = reusable;
        }
        self.flush()
    }
}

struct Workspace {
    name: String,
    project: ProjectInfo,
    console: Console,
    clients: BTreeMap<usize, Client>,
}

impl Workspace {
    fn handle(&mut self, id: usize, msg: ClientMessage) -> io::Result<()> {
        let client = self.clients.get_mut(&id).expect("current pipe exists");
        match msg {
            ClientMessage::Attach { cols, rows, .. } | ClientMessage::Resize { cols, rows } => {
                if matches!(msg, ClientMessage::Attach { .. }) {
                    client.baseline = true;
                } else if client.viewport.is_none() || client.viewport == Some((cols, rows)) {
                    return Ok(());
                }
                client.viewport = Some((cols, rows));
                self.fit_viewports()?;
                self.paint()?;
            }
            ClientMessage::FocusGained | ClientMessage::Refresh => {
                client.baseline = true;
                client.paint(&self.console.terminal)?;
            }
            ClientMessage::Command(
                command @ (uniterm_proto::Command::LocalMachine | uniterm_proto::Command::Servers),
            ) if client.viewport.is_some() => {
                client.queue(ServerMessage::MachineNavigation {
                    local: command == uniterm_proto::Command::LocalMachine,
                })?;
            }
            ClientMessage::Input(bytes) if client.viewport.is_some() => {
                let bytes = if self.console.terminal.keyboard_disambiguation() {
                    for &byte in &bytes {
                        client.keyboard.observe_byte(byte);
                    }
                    bytes
                } else {
                    match client.keyboard.legacy_keys(&bytes, None) {
                        std::borrow::Cow::Borrowed(_) => bytes,
                        std::borrow::Cow::Owned(translated) => translated,
                    }
                };
                if !self.console.send(bytes) {
                    client.queue(ServerMessage::Bell)?;
                }
            }
            ClientMessage::PaneSend { pane, bytes } => {
                let found = pane == PANE;
                let accepted = found && self.console.send(bytes);
                client.queue(ServerMessage::PaneSent {
                    pane,
                    found,
                    accepted,
                })?;
            }
            ClientMessage::PaneRead { pane, lines } => {
                let found = pane == PANE;
                let text = if found {
                    self.console
                        .terminal
                        .automation_output_text(lines.clamp(1, 512) as usize)
                } else {
                    String::new()
                };
                client.queue(ServerMessage::PaneOutput {
                    pane,
                    found,
                    text,
                    truncated: lines > 512,
                })?;
            }
            ClientMessage::ListInfo => client.queue(ServerMessage::Info {
                windows: 1,
                panes: 1,
            })?,
            ClientMessage::WorkspaceState | ClientMessage::ProjectSwitch { project: PROJECT } => {
                client.queue(ServerMessage::Workspace {
                    name: self.name.clone(),
                    active_project: PROJECT,
                    projects: vec![self.project.clone()],
                })?;
            }
            ClientMessage::Detach => {
                client.viewport = None;
                client.detaching = true;
                client.queue(ServerMessage::Detached)?;
                // Disconnect can race the console host's exit. A failed
                // geometry change leaves its last confirmed grid intact.
                if self.fit_viewports().unwrap_or(false) {
                    self.paint()?;
                }
            }
            ClientMessage::KillServer => {
                client.exit_receipt = true;
                self.console.close();
            }
            _ => {}
        }
        Ok(())
    }
    fn fit_viewports(&mut self) -> io::Result<bool> {
        let size = self
            .clients
            .values()
            .filter_map(|c| c.viewport)
            .reduce(|(w, h), (cw, ch)| (w.min(cw), h.min(ch)));
        let Some((w, h)) = size else {
            return Ok(false);
        };
        let changed = self.console.resize(w, h)?;
        if changed {
            for client in self.clients.values_mut() {
                client.baseline = client.viewport.is_some();
            }
        }
        Ok(changed)
    }

    fn paint(&mut self) -> io::Result<()> {
        loop {
            let count = self.clients.len();
            self.clients
                .retain(|_, c| c.paint(&self.console.terminal).is_ok());
            self.console.terminal.grid_mut().clear_damage();
            if count == self.clients.len() || !self.fit_viewports().unwrap_or(false) {
                return Ok(());
            }
        }
    }
    fn ready(&mut self, id: usize, readable: bool, writable: bool) -> io::Result<()> {
        if writable {
            let client = self.clients.get_mut(&id).unwrap();
            client.flush()?;
            if client.detaching && client.pending.is_empty() {
                self.clients.remove(&id);
                return Ok(());
            }
            if client.baseline {
                client.paint(&self.console.terminal)?;
            }
        }
        if readable {
            let mut buf = [0; 8192];
            // Drain edge-triggered reads, decoding each chunk before buffering more.
            while let Some(client) = self.clients.get_mut(&id) {
                match client.pipe.read(&mut buf) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(n) => client.decoder.push(&buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e),
                }
                while let Some(msg) = self
                    .clients
                    .get_mut(&id)
                    .and_then(|c| c.decoder.decode_client().transpose())
                    .transpose()
                    .map_err(|e| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid client frame: {e:?}"),
                        )
                    })?
                {
                    self.handle(id, msg)?;
                    if self.clients.get(&id).is_some_and(|c| c.detaching) {
                        if self.clients[&id].pending.is_empty() {
                            self.clients.remove(&id);
                        }
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }
}

fn listener(
    endpoint: &pipe::Endpoint,
    registry: &Registry,
    token: Token,
    first: bool,
) -> io::Result<NamedPipe> {
    let mut pipe = endpoint.listen(first)?;
    registry.register(&mut pipe, token, Interest::READABLE | Interest::WRITABLE)?;
    match pipe.connect() {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
        Err(e) => return Err(e),
    }
    Ok(pipe)
}

/// Serve a native Windows shell in the caller's working directory. The
/// Workspace survives terminal detach until the shell exits or a user stops it.
pub fn serve(workspace: &str, shell: Option<&OsStr>) -> io::Result<()> {
    let endpoint = pipe::Endpoint::new(workspace)?;
    let _workspace = endpoint.claim()?;
    let mut poll = Poll::new()?;
    let mut next = Token(1);
    let mut waiting = listener(&endpoint, poll.registry(), next, true)?;
    let wake = Arc::new(Waker::new(poll.registry(), PTY)?);
    let root = std::env::current_dir()?;
    let project = ProjectInfo {
        id: PROJECT,
        name: root
            .file_name()
            .unwrap_or(OsStr::new(workspace))
            .to_string_lossy()
            .into_owned(),
        root: root.to_string_lossy().into_owned(),
        tabs: 1,
        panes: 1,
        active: true,
        attention: 0,
        worktree: None,
    };
    let mut state = Workspace {
        name: workspace.to_owned(),
        project,
        console: Console::start(workspace, shell, wake)?,
        clients: BTreeMap::new(),
    };
    let _catalog_entry = endpoint.publish()?;
    let mut events = Events::with_capacity(64);
    let mut running = true;
    while running {
        poll.poll(&mut events, None)?;
        for event in &events {
            let token = event.token();
            if token == PTY {
                running = state.console.drain();
                state.paint()?;
            } else {
                if token == next {
                    next = Token(
                        next.0
                            .checked_add(1)
                            .ok_or_else(|| io::Error::other("connection identity exhausted"))?,
                    );
                    let replacement = listener(&endpoint, poll.registry(), next, false)?;
                    let pipe = std::mem::replace(&mut waiting, replacement);
                    if pipe.take_error()?.is_some() {
                        continue;
                    }
                    state.clients.insert(token.0, Client::new(pipe));
                }
                if state.clients.contains_key(&token.0)
                    && state
                        .ready(token.0, event.is_readable(), event.is_writable())
                        .is_err()
                {
                    let removed = state.clients.remove(&token.0);
                    if removed.is_some_and(|c| c.viewport.is_some())
                        && state.fit_viewports().unwrap_or(false)
                    {
                        state.paint()?;
                    }
                }
            }
            if !running {
                break;
            }
        }
    }
    // Let live attachments receive the final grid and exit frame. A client
    // that stopped reading cannot hold the server (or its Job) indefinitely.
    drop(waiting);
    state.clients.retain(|_, client| {
        if client.viewport.is_none() && !client.exit_receipt {
            return false;
        }
        if client.baseline && client.viewport.is_some() {
            // A previously backpressured viewport needs its final authoritative
            // frame after all earlier ordered writes.
            if client.render(&state.console.terminal, true).is_err() {
                return false;
            }
        }
        client.queue(ServerMessage::Exited).is_ok()
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !state.clients.is_empty() {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        poll.poll(&mut events, Some(left))?;
        for event in &events {
            let id = event.token().0;
            if let Some(client) = state.clients.get_mut(&id) {
                if event.is_readable() {
                    // Only disconnects matter during shutdown; allow clients to
                    // close after receiving the ordered terminal frames.
                    let mut discard = [0; 4096];
                    match client.pipe.read(&mut discard) {
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                        Ok(n) if n > 0 => (),
                        _ => {
                            state.clients.remove(&id);
                            continue;
                        }
                    }
                }
                if event.is_writable() && client.flush().is_err() {
                    state.clients.remove(&id);
                }
            }
        }
    }
    Ok(())
}
