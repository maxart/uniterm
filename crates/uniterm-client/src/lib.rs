// The native Win32 console front-end is packaged in uniterm-cli.
#![cfg(unix)]

//! `uniterm-client` - the thin attach client.
//!
//! It connects to the server's Unix socket, puts the real terminal into raw
//! mode, forwards keystrokes as input, and paints the render-op frames the
//! server sends. State lives in the server; this process is disposable, which
//! is the whole point of the client-server split (`docs/03`/`docs/04`).
//!
//! Persistent Pane and Observatory content is painted from the server's
//! damage-tracked render ops, never redrawn client-side. `ratatui` is reserved
//! for low-frequency dialogs and management surfaces in this crate.

use std::io::Read;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::Path;

use mio::net::UnixStream;
use mio::unix::SourceFd;
use mio::{Events, Interest, Poll, Token};
use uniterm_proto::{
    encode_frame, ClientMessage, Command, FrameDecoder, PaneAttachRole, ServerMessage,
};

mod about;
mod actions;
pub mod agents;
mod chime;
mod combined;
mod connection;
mod tab_move;
pub use connection::ConnectionInput;
mod inbox;
mod input;
pub mod machines;
pub mod menu;
pub mod observatory;
pub mod overlay;
mod overwatch;
mod palette;
pub mod projects;
mod requests;
mod resize;
pub mod sessions;
pub mod settings;
pub mod task;
pub mod taskview;
pub mod text_input;
mod theme_picker;
mod tty;
use about::AboutView;
use actions::{
    apply_about_action, apply_agents_action, apply_new_project_action, apply_observatory_action,
    apply_project_action, apply_settings_action, apply_task_action, close_confirmation,
    open_desktop_url, run_menu_action, submit_task, RenameTarget, Surface,
};
use agents::{AgentsAction, AgentsView};
use input::{
    begin_quick_actions, handle_menu_keys, process_input_with_bindings, scan_stdin_chunk,
    strip_focus_events, Action, MenuKeys, PrefixState, DETACH_KEY,
};
use menu::MenuState;
use observatory::{ObservatoryAction, ObservatoryView};
use overlay::Overlay;
use projects::{NewProjectAction, NewProjectView, ProjectsView};
pub use requests::{
    activate_server, agent_explain, agent_launch, agent_wait, artifact_list, control,
    control_exchange, control_request, delegation_arm, delegation_disarm, delegation_explain,
    delegation_status, development_servers, hierarchy_focus, import_workspace, instruction_add,
    instruction_cancel, instruction_list, instruction_replace, instruction_send_now, kill_server,
    orchestration_submit, pane_focus, pane_list, pane_read, pane_send, pane_wait_output,
    query_info, run_fork, run_list, tab_move, waiting_act, waiting_list, workflow_submit,
    workspace_request, worktree_request, AgentWaitResult, PaneWaitResult,
};
use sessions::{SessionAction, SessionsState};
use settings::{SettingsAction, SettingsView};
use std::path::PathBuf;
use task::{LineInput, TaskInput};
use taskview::{TaskAction, TaskView};
use text_input::{decode_key, LineKey};
use tty::{
    drain_server_messages, flush, install_winch, load_client_config, sanitize_terminal_title,
    service_server_output, tty_size, write_stdout, write_sync_frame, TtyGuard,
};
use uniterm_core::menu::MenuAction;
use uniterm_proto::{ChromeMenu, MouseKind};

/// Why [`attach_once`] returned: the client is done, or the user picked
/// another session to attach to (the outer loop reconnects).
enum Outcome {
    Machine(uniterm_core::machine::MachineProfile),
    LocalMachine,
    Exit,
    Switch(PathBuf),
    ReviveWorkspace(String),
    RemoteWorkspace(String),
    MigrateDesktop,
    Update,
}

/// Why the attach UI returned to the CLI front door.
pub enum AttachOutcome {
    /// A saved SSH target selected in the client-local Servers surface.
    Machine(uniterm_core::machine::MachineProfile, PathBuf),
    /// Return to the local attach loop without affecting remote sessions.
    LocalMachine,
    Exit,
    /// A stopped Workspace was selected. The CLI starts its server before
    /// attaching the retained terminal.
    ReviveWorkspace(String),
    /// A remote Workspace was selected. The SSH front door replaces its
    /// bridge and attaches to this host-owned Workspace by name.
    RemoteWorkspace(String),
    /// Settings requested the interactive Uniterm Desktop importer. The CLI
    /// restores the shell terminal before running it.
    MigrateDesktop,
    /// About or Settings requested a one-shot update of the local binaries.
    Update(PathBuf),
    /// Remote update uses the host's Workspace name across disposable SSH
    /// bridges. Legacy bridges may only have the original SSH selector.
    RemoteUpdate(Option<String>),
}

/// Initial surfaces requested by the CLI when entering the attach UI.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AttachOptions {
    /// Reopen Servers with an SSH failure while keeping Local usable.
    pub machine_error: Option<String>,
    /// Probe live Workspace sockets and open the switcher after attaching.
    pub open_workspaces: bool,
    /// The socket is a local SSH bridge, so sibling local sockets are not
    /// remote Workspaces. Host catalog requests and selected Workspace
    /// handoffs therefore travel through the server protocol by name.
    pub remote: bool,
    /// SSH destination selected by this client, including direct command-line connections.
    pub remote_target: Option<String>,
    /// Saved profile used to connect, so identical aliases can be distinguished.
    pub remote_profile: Option<u64>,
}

/// A read-only overlay plus the structured rows behind it, so a mouse click can
/// be resolved back to an action (jump to an agent's window, etc.).
enum View {
    Inbox(Box<inbox::InboxView>),
    Observatory(ObservatoryView),
}

impl View {
    fn render(&self, cols: u16, rows: u16) -> Vec<u8> {
        match self {
            View::Inbox(inbox) => inbox.render(cols, rows),
            View::Observatory(observatory) => observatory.render(cols, rows),
        }
    }
}

fn input_inbox(
    view: &mut Option<View>,
    out: &mut Vec<u8>,
    cols: u16,
    rows: u16,
    input: impl FnOnce(&mut inbox::InboxView, &mut Vec<u8>) -> bool,
) {
    let Some(View::Inbox(reader)) = view else {
        return;
    };
    let before = reader.position();
    if input(reader, out) {
        *view = None;
        out.extend(encode_frame(&ClientMessage::Refresh));
    } else if before != reader.position() {
        write_stdout(&reader.render(cols, rows));
    }
}

const STDIN: Token = Token(0);
const SERVER: Token = Token(1);
const WINCH: Token = Token(2);

/// Placeholder retained for the Phase 0 smoke test.
pub fn describe() -> &'static str {
    "uniterm-client: attach client + Observatory"
}

/// Attach to the server at `sock_path`. Blocks until the user detaches or the
/// pane's process exits, then restores the terminal. Picking a session in the
/// switcher reconnects to that session's socket without leaving raw mode.
pub fn attach(sock_path: &Path) -> std::io::Result<AttachOutcome> {
    attach_with_options(sock_path, AttachOptions::default())
}

/// Attach with an optional initial Workspace switcher. Migration uses this to
/// make every newly imported Workspace visible without another detach cycle.
pub fn attach_with_options(
    sock_path: &Path,
    options: AttachOptions,
) -> std::io::Result<AttachOutcome> {
    AttachTerminal::default().attach(sock_path, options)
}

/// The launcher's side of a handoff: prepare `name` for the action and, for
/// a local creation, report the socket the new server bound.
pub type PrepareWorkspace<'a> =
    dyn FnMut(WorkspacePreparation<'_>, &str, RawFd) -> std::io::Result<Option<PathBuf>> + 'a;

/// A destination the CLI must prepare before the client relinquishes the current attachment.
pub enum WorkspacePreparation<'a> {
    /// Connect to an existing or selected SSH Workspace.
    ConnectRemote(&'a str),
    /// Start a fresh local Workspace using the launcher’s readiness handshake.
    /// The launcher returns the socket the new server bound.
    CreateLocal,
    /// Start a fresh Workspace through the selected remote transport.
    CreateRemote(&'a str),
}

/// Own the physical terminal across socket and SSH handoffs. The front door
/// releases it explicitly only for an interactive shell command or final exit.
#[derive(Default)]
pub struct AttachTerminal {
    tty: Option<TtyGuard>,
    // Host snapshots for the opt-in combined Projects rail. They live exactly
    // as long as this terminal's session and are never written to disk.
    combined: combined::Registry,
}

impl AttachTerminal {
    /// Hand terminal ownership back to a cooked interactive command.
    pub fn release(&mut self) {
        self.tty = None;
    }

    /// Attach while retaining this physical terminal for subsequent hosts.
    pub fn attach(
        &mut self,
        sock_path: &Path,
        options: AttachOptions,
    ) -> std::io::Result<AttachOutcome> {
        self.attach_preparing(sock_path, options, &mut |_, _, _| Ok(()))
    }

    /// Prepare a selected SSH bridge before relinquishing the current socket.
    /// A failed or cancelled handshake leaves the user on the same Workspace.
    pub fn attach_preparing(
        &mut self,
        sock_path: &Path,
        options: AttachOptions,
        prepare: &mut dyn FnMut(&str, &str, RawFd) -> std::io::Result<()>,
    ) -> std::io::Result<AttachOutcome> {
        self.attach_with_workspace_preparation(sock_path, options, &mut |action, name, fd| {
            match action {
                WorkspacePreparation::ConnectRemote(target) => {
                    prepare(target, name, fd).map(|()| None)
                }
                _ => Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "Workspace creation requires the Uniterm CLI launcher",
                )),
            }
        })
    }

    /// Keep this terminal attached until the host confirms a requested creation or connection.
    /// A local creation returns the socket to switch to.
    pub fn attach_with_workspace_preparation(
        &mut self,
        sock_path: &Path,
        options: AttachOptions,
        prepare: &mut PrepareWorkspace<'_>,
    ) -> std::io::Result<AttachOutcome> {
        if !options.remote {
            refuse_own_workspace(sock_path, std::env::var_os("UNITERM_SOCKET").as_deref())?;
        }
        let cfg = load_client_config();
        overlay::set_ui_theme(cfg.theme);
        self.combined.seed(cfg.combined_projects);
        let mut wait_for_destination = self.tty.is_some();
        if self.tty.is_none() {
            self.tty = Some(TtyGuard::enable(libc::STDIN_FILENO, true)?);
        }
        let winch = install_winch()?;
        let mut current = sock_path.to_path_buf();
        let mut open_workspaces = options.open_workspaces;
        loop {
            let (outcome, active_socket, remote_name) = attach_once(
                &current,
                &cfg,
                winch.read,
                open_workspaces,
                wait_for_destination,
                &options,
                Handoff {
                    prepare: &mut *prepare,
                    combined: &mut self.combined,
                },
            )?;
            match outcome {
                Outcome::Machine(profile) => {
                    return Ok(AttachOutcome::Machine(profile, active_socket))
                }
                Outcome::LocalMachine => return Ok(AttachOutcome::LocalMachine),
                Outcome::Exit => return Ok(AttachOutcome::Exit),
                Outcome::Switch(next) => {
                    if !options.remote {
                        refuse_own_workspace(&next, std::env::var_os("UNITERM_SOCKET").as_deref())?;
                    }
                    current = next;
                    open_workspaces = false;
                    wait_for_destination = true;
                }
                Outcome::ReviveWorkspace(name) => return Ok(AttachOutcome::ReviveWorkspace(name)),
                Outcome::RemoteWorkspace(name) => return Ok(AttachOutcome::RemoteWorkspace(name)),
                Outcome::MigrateDesktop => return Ok(AttachOutcome::MigrateDesktop),
                Outcome::Update if options.remote => {
                    return Ok(AttachOutcome::RemoteUpdate(remote_name))
                }
                Outcome::Update => return Ok(AttachOutcome::Update(active_socket)),
            }
        }
    }
}

/// Refuse a whole-Workspace attach from inside one of that Workspace's own
/// Panes (`own` is the Pane's `$UNITERM_SOCKET`). The server sizes the shared
/// layout to the smallest client, so such a client shrinks its own Pane, which
/// shrinks the client again, until every client is left with one row.
fn refuse_own_workspace(target: &Path, own: Option<&std::ffi::OsStr>) -> std::io::Result<()> {
    let Some(own) = own.map(Path::new) else {
        return Ok(());
    };
    let same = target == own
        || matches!(
            (std::fs::canonicalize(target), std::fs::canonicalize(own)),
            (Ok(a), Ok(b)) if a == b
        );
    if !same {
        return Ok(());
    }
    let name = target
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| target.display().to_string());
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "already inside Workspace '{name}'; attaching to it from one of its own Panes \
             would shrink it to a single row (use the outer client, or attach to another Workspace)"
        ),
    ))
}

/// Attach the local terminal directly to one server-owned Pane.
///
/// The Pane keeps its existing PTY geometry. Resize signals request an
/// authoritative repaint but never resize the Pane, and observer input is
/// discarded locally as well as rejected by the server.
pub fn pane_attach(
    sock_path: &Path,
    pane: uniterm_core::PaneId,
    role: PaneAttachRole,
) -> std::io::Result<()> {
    let cfg = load_client_config();
    let _tty = TtyGuard::enable(libc::STDIN_FILENO, false)?;
    let winch = install_winch()?;
    pane_attach_once(sock_path, pane, role, cfg.prefix, winch.read)
}

fn pane_attach_once(
    sock_path: &Path,
    pane: uniterm_core::PaneId,
    role: PaneAttachRole,
    prefix: u8,
    winch_fd: RawFd,
) -> std::io::Result<()> {
    let mut stream = UnixStream::connect(sock_path)?;
    let mut poll = Poll::new()?;
    poll.registry()
        .register(&mut stream, SERVER, Interest::READABLE)?;
    let stdin_fd = libc::STDIN_FILENO;
    poll.registry()
        .register(&mut SourceFd(&stdin_fd), STDIN, Interest::READABLE)?;
    poll.registry()
        .register(&mut SourceFd(&winch_fd), WINCH, Interest::READABLE)?;

    let mut server_out = encode_frame(&ClientMessage::PaneAttach { pane, role });
    let mut decoder = FrameDecoder::new();
    let mut events = Events::with_capacity(16);
    let mut server_write_interest = false;
    let mut prefix_pending = false;
    let mut direct_keyboard = uniterm_core::keyboard::KeyboardInput::default();
    let mut direct_prefix_paste = uniterm_core::keyboard::KeyboardInput::default();
    let mut direct_key_pending = Vec::new();
    let mut current_role = role;
    let mut accepted = false;
    let mut rejected = None;
    let mut detaching = false;
    service_server_output(
        poll.registry(),
        &mut stream,
        &mut server_out,
        &mut server_write_interest,
    )?;

    let mut resizes = resize::ResizeCoalescer::default();
    'attached: loop {
        let timeout = resizes.timeout(std::time::Instant::now());
        match poll.poll(&mut events, timeout) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
        for event in events.iter() {
            match event.token() {
                STDIN if event.is_readable() && accepted && !detaching => {
                    // Keystrokes must not overtake a held resize.
                    if let Some((cols, rows)) = resizes.take_pending() {
                        server_out.extend(encode_frame(&ClientMessage::Resize { cols, rows }));
                    }
                    let mut buf = [0u8; 4096];
                    loop {
                        // SAFETY: stdin is registered and `buf` is live.
                        let read = unsafe {
                            libc::read(stdin_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                        };
                        if read == 0 {
                            server_out.extend(encode_frame(&ClientMessage::Detach));
                            detaching = true;
                            break;
                        }
                        if read < 0 {
                            let error = std::io::Error::last_os_error();
                            if error.kind() == std::io::ErrorKind::Interrupted {
                                continue;
                            }
                            break;
                        }
                        let mut input = Vec::with_capacity(read as usize);
                        let mut raw = if direct_key_pending.is_empty() {
                            std::borrow::Cow::Borrowed(&buf[..read as usize])
                        } else {
                            let mut raw = std::mem::take(&mut direct_key_pending);
                            raw.extend_from_slice(&buf[..read as usize]);
                            std::borrow::Cow::Owned(raw)
                        };
                        if raw.contains(&0x1b) {
                            let partial = input::split_partial_escape(raw.to_mut());
                            if input::incomplete_csi_key(&partial) {
                                direct_key_pending = partial;
                            } else {
                                raw.to_mut().extend_from_slice(&partial);
                            }
                        }
                        let keys = direct_keyboard.legacy_keys(&raw, Some(prefix));
                        for byte in keys.iter() {
                            if direct_prefix_paste.observe_byte(*byte) {
                                input.push(*byte);
                                continue;
                            }
                            if prefix_pending {
                                prefix_pending = false;
                                if *byte == DETACH_KEY {
                                    server_out.extend(encode_frame(&ClientMessage::Detach));
                                    detaching = true;
                                    input.clear();
                                    break;
                                }
                                input.push(prefix);
                                if *byte != prefix {
                                    input.push(*byte);
                                }
                            } else if *byte == prefix {
                                prefix_pending = true;
                            } else {
                                input.push(*byte);
                            }
                        }
                        if !input.is_empty() {
                            if current_role.can_control() {
                                server_out.extend(encode_frame(&ClientMessage::Input(input)));
                            } else {
                                write_stdout(b"\x07");
                            }
                        }
                        if detaching || (read as usize) < buf.len() {
                            break;
                        }
                    }
                    service_server_output(
                        poll.registry(),
                        &mut stream,
                        &mut server_out,
                        &mut server_write_interest,
                    )?;
                }
                WINCH if event.is_readable() => {
                    let mut buf = [0u8; 64];
                    // SAFETY: this is the owned non-blocking signal pipe.
                    while unsafe {
                        libc::read(winch_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                    } > 0
                    {}
                    // Hold the size until the storm settles; the flush below
                    // the event loop sends one Resize for the whole gesture.
                    resizes.note(tty_size(libc::STDOUT_FILENO), std::time::Instant::now());
                }
                SERVER => {
                    if event.is_readable() {
                        let mut buf = [0u8; 16 * 1024];
                        let mut messages = Vec::new();
                        let mut disconnect = None;
                        loop {
                            match stream.read(&mut buf) {
                                Ok(0) => {
                                    disconnect = Some(server_disconnect_error(
                                        "direct Pane connection",
                                        None,
                                    ));
                                    break;
                                }
                                Ok(read) => {
                                    decoder.push(&buf[..read]);
                                    drain_server_messages(&mut decoder, &mut messages).map_err(
                                        |error| {
                                            std::io::Error::new(
                                                std::io::ErrorKind::InvalidData,
                                                format!("invalid direct Pane frame: {error:?}"),
                                            )
                                        },
                                    )?;
                                }
                                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                    break
                                }
                                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                                    continue
                                }
                                Err(error) => {
                                    disconnect = Some(server_disconnect_error(
                                        "direct Pane connection",
                                        Some(error),
                                    ));
                                    break;
                                }
                            }
                        }
                        let mut render = Vec::new();
                        for message in messages {
                            match message {
                                ServerMessage::RenderOps(ops) => render.extend_from_slice(&ops),
                                ServerMessage::PaneAttached {
                                    pane: attached,
                                    role,
                                    ..
                                } if attached == pane => {
                                    current_role = role;
                                    accepted = true;
                                }
                                ServerMessage::PaneAttachRejected {
                                    pane: rejected_pane,
                                    reason,
                                } if rejected_pane == pane => {
                                    rejected = Some(reason);
                                    break 'attached;
                                }
                                ServerMessage::PaneAttachRevoked { pane: revoked, .. }
                                    if revoked == pane =>
                                {
                                    current_role = PaneAttachRole::Observer;
                                    write_stdout(b"\x07");
                                }
                                ServerMessage::Bell => write_stdout(b"\x07"),
                                ServerMessage::Chime {
                                    kind,
                                    sound,
                                    file,
                                    pane_active,
                                } => {
                                    // A single-Pane attach cannot see terminal
                                    // focus; treat the terminal as focused.
                                    if chime::should_sound(kind, pane_active, true)
                                        && chime::play(kind, sound, &file) == chime::Playback::Bell
                                    {
                                        write_stdout(b"\x07");
                                    }
                                }
                                ServerMessage::Detached | ServerMessage::Exited => break 'attached,
                                ServerMessage::WindowTitle { title } => {
                                    let title = sanitize_terminal_title(&title);
                                    write_stdout(format!("\x1b]0;{title}\x07").as_bytes());
                                }
                                _ => {}
                            }
                        }
                        if !render.is_empty() {
                            write_sync_frame(&render);
                        }
                        if let Some(error) = disconnect {
                            return Err(error);
                        }
                    }
                    if event.is_writable() {
                        service_server_output(
                            poll.registry(),
                            &mut stream,
                            &mut server_out,
                            &mut server_write_interest,
                        )?;
                    }
                }
                _ => {}
            }
        }
        if let Some((cols, rows)) = resizes.take_due(std::time::Instant::now()) {
            server_out.extend(encode_frame(&ClientMessage::Resize { cols, rows }));
            service_server_output(
                poll.registry(),
                &mut stream,
                &mut server_out,
                &mut server_write_interest,
            )?;
        }
    }
    if let Some(reason) = rejected {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            reason,
        ));
    }
    if !accepted {
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "server closed before accepting the direct Pane attachment",
        ));
    }
    Ok(())
}

/// The name form retains an invalid entry so either input method can correct it.
fn submitted_workspace_name(input: &mut LineInput) -> Option<String> {
    match uniterm_proto::validate_workspace_name(&input.buf) {
        Ok(()) => Some(input.buf.clone()),
        Err(error) => {
            input.error = Some(error.to_string());
            None
        }
    }
}

/// Where a freshly created local Workspace listens: the socket its launcher
/// reported. The sibling of the current socket is only a fallback for an
/// embedder that reports none; it is wrong whenever this attachment came
/// through a socket outside the runtime directory.
fn created_socket(current: &Path, name: &str, bound: Option<PathBuf>) -> PathBuf {
    bound.unwrap_or_else(|| current.with_file_name(format!("{name}.sock")))
}

#[cfg(test)]
mod created_socket_tests {
    use super::created_socket;
    use std::path::{Path, PathBuf};

    #[test]
    fn a_created_workspace_is_reached_through_the_socket_it_bound() {
        // Attached through a socket outside the runtime directory.
        let current = Path::new("/tmp/elsewhere/old.sock");
        let bound = PathBuf::from("/run/user/1000/uniterm/new.sock");
        assert_eq!(created_socket(current, "new", Some(bound.clone())), bound);
        // Without a reported socket the sibling remains the only guess.
        assert_eq!(
            created_socket(current, "new", None),
            Path::new("/tmp/elsewhere/new.sock")
        );
    }
}

/// What outlives one connection: how the next host is prepared, and what this
/// terminal has learned about the hosts it visited.
struct Handoff<'a> {
    prepare: &'a mut PrepareWorkspace<'a>,
    combined: &'a mut combined::Registry,
}

/// One connection to one server: the whole attach loop. Returns how it ended
/// (exit, or a switch to another session's socket).
fn attach_once(
    sock_path: &Path,
    cfg: &uniterm_core::Config,
    winch_fd: RawFd,
    open_workspaces: bool,
    mut wait_for_destination: bool,
    options: &AttachOptions,
    handoff: Handoff<'_>,
) -> std::io::Result<(Outcome, PathBuf, Option<String>)> {
    let Handoff { prepare, combined } = handoff;
    let remote = options.remote;
    let origin = combined::Origin::of(options);
    let mut combined_link = combined::Link::default();
    let mut combined_left = false;
    // A Quick actions entry for another host's Project, resolved once the
    // input batch that chose it has been handled.
    let mut combined_pick = None;
    // "Move to..." chosen in a menu: whether it came from a Tab context menu.
    let mut tab_move_ask: Option<bool> = None;
    let mut tab_move = tab_move::TabMove::default();
    let mut create_workspace = None;
    let mut machines_open = false;
    if options.machine_error.is_some() {
        // The selected host never appeared; nothing may be focused instead.
        combined.clear_pending();
    }
    let prefix = cfg.prefix;
    // Where the status line sits, mirroring the server's chrome area. A
    // keyboard-opened command menu uses this to choose its vertical side.
    let mut status_top = cfg.status_position == uniterm_core::StatusPosition::Top;
    let mut confirm_close = cfg.confirm_close;
    let mut confirm_tab_close = cfg.confirm_tab_close;
    // Shadowed mutable: a session rename moves the socket, and the server
    // notifies us so switcher/current detection and the rename prefill follow.
    let mut sock_path = sock_path.to_path_buf();
    let mut remote_name = None;
    let mut stream = UnixStream::connect(&sock_path)?;
    let (mut cols, mut rows) = tty_size(libc::STDOUT_FILENO);
    let mut outcome = Outcome::Exit;

    let mut poll = Poll::new()?;
    poll.registry()
        .register(&mut stream, SERVER, Interest::READABLE)?;
    let stdin_fd = libc::STDIN_FILENO;
    poll.registry()
        .register(&mut SourceFd(&stdin_fd), STDIN, Interest::READABLE)?;
    poll.registry()
        .register(&mut SourceFd(&winch_fd), WINCH, Interest::READABLE)?;

    let machine_waker = std::sync::Arc::new(mio::Waker::new(poll.registry(), Token(73))?);
    let mut machines = options.machine_error.as_deref().map(|error| {
        machines::MachinesView::open(machine_waker.clone(), options, None, Some(error))
    });
    // Outbound bytes to the server, starting with the Attach handshake.
    let mut server_out = encode_frame(&ClientMessage::Attach {
        term: std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".into()),
        cols,
        rows,
    });
    let mut decoder = FrameDecoder::new();
    let mut prefix_state = PrefixState::default();
    let mut keyboard_input = uniterm_core::keyboard::KeyboardInput::default();
    // The New Task overlay input, drawn client-side on top of the pane frame.
    // `None` when closed.
    let mut task: Option<TaskInput> = None;
    // A read-only overlay (Observatory/Tasks) + its rows. Any key closes it; a
    // click on a row can act (jump to a window).
    let mut view: Option<View> = None;
    // The open menu-bar dropdown (MB3) and the Rename-tab input (MB5).
    let mut menu: Option<MenuState> = None;
    let mut rename: Option<(LineInput, RenameTarget)> = None;
    let mut overwatch_state = uniterm_core::overwatch::State::default();
    let mut overwatch_picker = crate::overwatch::Picker::default();
    // Prefill for the session-rename input (edit, don't retype).
    let mut session_name: String = sock_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    // The session-switcher modal (S3).
    let mut sessions = open_workspaces.then(|| SessionsState::open(&sock_path));
    // The task-manager modal (AG7 v2).
    let mut taskman: Option<TaskView> = None;
    // The Manage Agents modal (AG8).
    let mut agentman: Option<AgentsView> = None;
    let mut settings: Option<SettingsView> = None;
    let mut about: Option<AboutView> = None;
    let mut projectman: Option<ProjectsView> = None;
    let mut new_project: Option<NewProjectView> = None;
    let mut directory_project_pending = None;
    let mut close_confirm: Option<(Overlay, ClientMessage)> = None;
    // Whether the user asked for the task-manager / Manage Agents modal and
    // the server's snapshot has not arrived yet. Replies also follow every
    // mutation (the modal re-projects server truth), so without this flag a
    // reply landing after the user closed the modal would reopen it.
    let mut tasks_pending = false;
    let mut agents_pending = false;
    let mut settings_pending = false;
    let mut projects_pending = false;
    let mut sessions_pending = false;
    let mut project_create_pending = false;
    // A clone hidden while it runs; see `open_project_flow`.
    let mut clone_parked: Option<NewProjectView> = None;
    let mut can_clone: Option<bool> = None;
    // Buffered partial mouse sequence across reads, a partial keyboard escape
    // sequence across reads (an arrow split over two reads must not be
    // misread as a lone Esc), and the last hover cell (to dedupe motion
    // events so we don't flood the server).
    let mut mouse_leftover: Vec<u8> = Vec::new();
    let mut key_pending: Vec<u8> = Vec::new();
    // Terminal focus as reported by the host (CSI I / CSI O). Assumed focused
    // until told otherwise; it only decides whether a completion chime for
    // the Pane already on screen is redundant.
    let mut terminal_focused = true;
    let mut last_hover: Option<(u16, u16)> = None;
    let mut last_drag: Option<(u16, u16)> = None;
    // A menu press owns its release even when its action closes the menu.
    let mut menu_mouse_press = false;
    let mut events = Events::with_capacity(64);
    let mut server_write_interest = false;

    if sessions.is_some() || machines.is_some() {
        server_out.extend(encode_frame(&ClientMessage::OverlayVisible { on: true }));
    }
    if combined.enabled() || combined.has_pending() {
        // One capability and hierarchy request per connection; both messages
        // predate the rail, so a legacy server answers them unchanged.
        server_out.extend(encode_frame(&ClientMessage::Settings));
        server_out.extend(encode_frame(&ClientMessage::WorkspaceState));
        combined_link.requested();
    }
    service_server_output(
        poll.registry(),
        &mut stream,
        &mut server_out,
        &mut server_write_interest,
    )?;

    let mut overlay_visible = sessions.is_some() || machines.is_some();
    let mut switcher_subscribed = false;
    let mut resizes = resize::ResizeCoalescer::default();
    'outer: loop {
        // epoll_wait is never auto-restarted (SA_RESTART does not apply), so
        // the SIGWINCH that *feeds* the resize pipe also interrupts the poll -
        // treat EINTR as a wakeup, not an error, or every resize detaches.
        let now = std::time::Instant::now();
        let timeout = resize::min_timeout(
            about.as_ref().map(|view| view.poll_timeout(now)),
            resizes.timeout(now),
        );
        let timeout = resize::min_timeout(timeout, machines.as_ref().and_then(|v| v.timeout(now)));
        if let Err(e) = poll.poll(&mut events, timeout) {
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        'events: for ev in events.iter() {
            match ev.token() {
                STDIN if ev.is_readable() && !wait_for_destination => {
                    // Keystrokes must not overtake a held resize: a program
                    // that asks for its window size on the next key has to
                    // see the geometry the user already dragged to.
                    if let Some((cols, rows)) = resizes.take_pending() {
                        server_out.extend(encode_frame(&ClientMessage::Resize { cols, rows }));
                    }
                    let mut buf = [0u8; 4096];
                    loop {
                        // SAFETY: valid fd, live buffer.
                        let n = unsafe {
                            libc::read(stdin_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                        };
                        // When the fd runs dry while a partial keyboard escape
                        // is held back, flush it as-is on this same wakeup: a
                        // genuinely lone Esc still closes its modal promptly.
                        let flush_pending = n < 0
                            && !key_pending.is_empty()
                            && !input::incomplete_csi_key(&key_pending)
                            && std::io::Error::last_os_error().kind()
                                == std::io::ErrorKind::WouldBlock;
                        if n > 0 || flush_pending {
                            let (mouse_events, mut passthrough) = if flush_pending {
                                (Vec::new(), std::mem::take(&mut key_pending))
                            } else {
                                // Pull mouse reports out of the stream first so
                                // they never reach the pane; feed the rest as
                                // keyboard, reassembling an escape sequence
                                // split across reads (a trailing partial is
                                // held for the next read of this drain).
                                scan_stdin_chunk(
                                    &buf[..n as usize],
                                    &mut mouse_leftover,
                                    &mut key_pending,
                                )
                            };
                            // A terminal resize can precede its SIGWINCH notification.
                            // Send the actual cell geometry before dispatching a press,
                            // including when the read and resize are ready in the same poll.
                            if mouse_events.iter().any(|(_, _, kind)| {
                                matches!(kind, MouseKind::Click | MouseKind::RightClick)
                            }) {
                                let actual = tty_size(libc::STDOUT_FILENO);
                                if actual != (cols, rows) {
                                    (cols, rows) = actual;
                                    server_out.extend(encode_frame(&ClientMessage::Resize {
                                        cols,
                                        rows,
                                    }));
                                }
                            }
                            for (mx, my, kind) in mouse_events {
                                if kind == MouseKind::Click {
                                    menu_mouse_press = menu.is_some() || rename.is_some();
                                } else if menu_mouse_press
                                    && matches!(kind, MouseKind::Drag | MouseKind::Release)
                                {
                                    if kind == MouseKind::Release {
                                        menu_mouse_press = false;
                                        last_drag = None;
                                    }
                                    continue;
                                }
                                if let Some(view) = &mut machines {
                                    let action = match kind {
                                        MouseKind::Click => view.click(cols, rows, mx, my),
                                        MouseKind::WheelUp => view.handle(b"\x1b[A"),
                                        MouseKind::WheelDown => view.handle(b"\x1b[B"),
                                        _ => machines::MachineAction::None,
                                    };
                                    match action {
                                        machines::MachineAction::Connect(profile) => {
                                            outcome = Outcome::Machine(profile);
                                            break 'events;
                                        }
                                        machines::MachineAction::Local if remote => {
                                            outcome = Outcome::LocalMachine;
                                            break 'outer;
                                        }
                                        machines::MachineAction::Local
                                        | machines::MachineAction::Close => {
                                            machines = None;
                                            server_out
                                                .extend(encode_frame(&ClientMessage::Refresh));
                                        }
                                        machines::MachineAction::Redraw => {
                                            view.repaint(cols, rows, &mut server_out)
                                        }
                                        machines::MachineAction::None => {}
                                    }
                                    continue;
                                }
                                if let Some(ms) = menu.as_mut().filter(|ms| ms.palette.is_some()) {
                                    let key: Option<&[u8]> = match kind {
                                        MouseKind::WheelUp => Some(b"\x1b[A"),
                                        MouseKind::WheelDown => Some(b"\x1b[B"),
                                        _ => None,
                                    };
                                    if let Some(key) = key {
                                        if !matches!(handle_menu_keys(key, ms), MenuKeys::None) {
                                            server_out
                                                .extend(encode_frame(&ClientMessage::Refresh));
                                        }
                                        continue;
                                    }
                                }
                                match kind {
                                    MouseKind::Hover => {
                                        // While a menu is open, hovering its
                                        // items moves the selection; otherwise
                                        // hover can reveal clipped labels, and only
                                        // when no overlay is capturing the mouse.
                                        if let Some(ms) = &mut menu {
                                            if let Some(i) = menu::item_at(
                                                ms, cols, rows, status_top, prefix, mx, my,
                                            ) {
                                                if ms.sel != i {
                                                    ms.sel = i;
                                                    write_stdout(&menu::render_menu(
                                                        ms, cols, rows, status_top, prefix,
                                                    ));
                                                }
                                            }
                                            continue;
                                        }
                                        if view.is_some()
                                            || task.is_some()
                                            || close_confirm.is_some()
                                            || rename.is_some()
                                            || sessions.is_some()
                                            || machines.is_some()
                                            || taskman.is_some()
                                            || agentman.is_some()
                                            || settings.is_some()
                                            || about.is_some()
                                            || new_project.is_some()
                                            || projectman.is_some()
                                            || last_hover == Some((mx, my))
                                        {
                                            continue;
                                        }
                                        last_hover = Some((mx, my));
                                        server_out.extend(encode_frame(&ClientMessage::Mouse {
                                            x: mx,
                                            y: my,
                                            kind,
                                        }));
                                    }
                                    MouseKind::Click if close_confirm.is_some() => {
                                        close_confirm = None;
                                        server_out.extend(encode_frame(&ClientMessage::Refresh));
                                    }
                                    MouseKind::Click if menu.is_some() => {
                                        let ms = menu.as_ref().unwrap();
                                        if let Some(i) = menu::item_at(
                                            ms, cols, rows, status_top, prefix, mx, my,
                                        ) {
                                            let action = ms.action_at(i);
                                            tab_move_ask = match action {
                                                MenuAction::MoveTabTo => Some(false),
                                                MenuAction::MoveClickedTabTo => Some(true),
                                                _ => None,
                                            };
                                            combined_pick = ms.external_at(i).zip(ms.project_at(i));
                                            // That id belongs to another host.
                                            let project = ms
                                                .project_at(i)
                                                .filter(|_| combined_pick.is_none());
                                            menu = None;
                                            server_out
                                                .extend(encode_frame(&ClientMessage::Refresh));
                                            match run_menu_action(
                                                action,
                                                project,
                                                confirm_close,
                                                confirm_tab_close,
                                                &mut server_out,
                                                &mut tasks_pending,
                                                &mut agents_pending,
                                            ) {
                                                Surface::None => {}
                                                Surface::Task => {
                                                    task = Some(TaskInput::new());
                                                    server_out.extend(encode_frame(
                                                        &ClientMessage::Suggest,
                                                    ));
                                                }
                                                Surface::Rename => {
                                                    rename = Some((
                                                        LineInput::new("Rename tab"),
                                                        RenameTarget::Window,
                                                    ))
                                                }
                                                Surface::NewWorkspace => {
                                                    rename = Some((
                                                        LineInput::new(
                                                            "New Workspace - enter a name",
                                                        ),
                                                        RenameTarget::NewWorkspace,
                                                    ));
                                                }
                                                Surface::RenameSession => {
                                                    rename = Some((
                                                        LineInput::with_text(
                                                            "Rename Workspace",
                                                            session_name.clone(),
                                                        ),
                                                        RenameTarget::Session,
                                                    ))
                                                }
                                                Surface::ChangeProjectDirectory(project) => {
                                                    directory_project_pending = Some(project);
                                                    server_out.extend(encode_frame(
                                                        &ClientMessage::WorkspaceState,
                                                    ));
                                                }
                                                Surface::OverwatchChoose(index) => {
                                                    if let Some(message) =
                                                        crate::overwatch::choose_provider(
                                                            &overwatch_state,
                                                            index,
                                                        )
                                                    {
                                                        server_out.extend(encode_frame(&message));
                                                    }
                                                }
                                                Surface::OverwatchPicker(action) => {
                                                    overwatch_picker.action(
                                                        action,
                                                        &overwatch_state,
                                                        &mut menu,
                                                        &mut rename,
                                                        &mut server_out,
                                                    );
                                                }
                                                Surface::RenameProject(project) => {
                                                    rename = Some((
                                                        LineInput::new("Rename Project"),
                                                        RenameTarget::Project(project),
                                                    ))
                                                }
                                                Surface::Sessions => {
                                                    if remote {
                                                        sessions_pending = true;
                                                        server_out.extend(encode_frame(
                                                            &ClientMessage::WorkspaceList,
                                                        ));
                                                    } else {
                                                        sessions =
                                                            Some(SessionsState::open(&sock_path));
                                                    }
                                                }
                                                Surface::Settings => {
                                                    settings_pending = true;
                                                }
                                                Surface::Inbox => {
                                                    let inbox =
                                                        inbox::InboxView::open(&mut server_out);
                                                    write_stdout(&inbox.render(cols, rows));
                                                    view = Some(View::Inbox(Box::new(inbox)));
                                                }
                                                Surface::About => {
                                                    tasks_pending = false;
                                                    agents_pending = false;
                                                    settings_pending = false;
                                                    projects_pending = false;
                                                    about = Some(AboutView::new());
                                                }
                                                Surface::Projects => {
                                                    projects_pending = true;
                                                }
                                                surface @ (Surface::NewProject
                                                | Surface::CloneProject) => {
                                                    actions::open_project_flow(
                                                        &mut new_project,
                                                        &mut clone_parked,
                                                        remote,
                                                        matches!(surface, Surface::CloneProject),
                                                        can_clone,
                                                        &mut server_out,
                                                    );
                                                }
                                                Surface::Confirm(message) => {
                                                    let overlay = close_confirmation(&message);
                                                    write_stdout(&overlay.render(cols, rows));
                                                    close_confirm = Some((overlay, *message));
                                                }
                                                Surface::Detach => {
                                                    server_out.extend(encode_frame(
                                                        &ClientMessage::Detach,
                                                    ));
                                                    let _ = flush(&mut stream, &mut server_out);
                                                    break 'outer;
                                                }
                                            }
                                        } else {
                                            let rect =
                                                menu::menu_rect(ms, cols, rows, status_top, prefix);
                                            if mx < rect.x
                                                || mx >= rect.x + rect.w
                                                || my < rect.y
                                                || my >= rect.y + rect.h
                                            {
                                                menu = None;
                                                server_out
                                                    .extend(encode_frame(&ClientMessage::Refresh));
                                            }
                                        }
                                    }
                                    MouseKind::Click if taskman.is_some() => {
                                        let action =
                                            taskman.as_mut().unwrap().click(cols, rows, mx, my);
                                        apply_task_action(
                                            action,
                                            &mut taskman,
                                            &mut server_out,
                                            cols,
                                            rows,
                                        );
                                    }
                                    MouseKind::Click if agentman.is_some() => {
                                        let action =
                                            agentman.as_mut().unwrap().click(cols, rows, mx, my);
                                        apply_agents_action(
                                            action,
                                            &mut agentman,
                                            &mut server_out,
                                            cols,
                                            rows,
                                        );
                                    }
                                    MouseKind::Click if settings.is_some() => {
                                        let action =
                                            settings.as_mut().unwrap().click(cols, rows, mx, my);
                                        let handoff = apply_settings_action(
                                            action,
                                            &mut settings,
                                            &mut server_out,
                                            cols,
                                            rows,
                                        );
                                        if let Some(next) = handoff {
                                            server_out.extend(encode_frame(&ClientMessage::Detach));
                                            let _ = flush(&mut stream, &mut server_out);
                                            outcome = next;
                                            break 'outer;
                                        }
                                    }
                                    MouseKind::Click if about.is_some() => {
                                        let action =
                                            about.as_ref().unwrap().click(cols, rows, mx, my);
                                        if apply_about_action(action, &mut about, &mut server_out) {
                                            server_out.extend(encode_frame(&ClientMessage::Detach));
                                            let _ = flush(&mut stream, &mut server_out);
                                            outcome = Outcome::Update;
                                            break 'outer;
                                        }
                                    }
                                    MouseKind::Click if new_project.is_some() => {
                                        let view = new_project.as_mut().unwrap();
                                        let inside = view.overlay().contains(cols, rows, mx, my);
                                        let action = if inside {
                                            // Footer commands act as their keys.
                                            view.click(cols, rows, mx, my)
                                        } else if view.is_cloning() {
                                            NewProjectAction::Park
                                        } else if view.can_close() {
                                            NewProjectAction::Close
                                        } else {
                                            NewProjectAction::None
                                        };
                                        apply_new_project_action(
                                            action,
                                            &mut new_project,
                                            &mut clone_parked,
                                            &mut project_create_pending,
                                            &mut server_out,
                                            cols,
                                            rows,
                                        );
                                    }
                                    MouseKind::Click if projectman.is_some() => {
                                        let action =
                                            projectman.as_mut().unwrap().click(cols, rows, mx, my);
                                        apply_project_action(
                                            action,
                                            &mut projectman,
                                            &mut new_project,
                                            &mut rename,
                                            &mut server_out,
                                            (cols, rows),
                                            actions::ProjectFlow {
                                                remote,
                                                parked: &mut clone_parked,
                                                can_clone,
                                            },
                                        );
                                    }
                                    MouseKind::Click if sessions.is_some() => {
                                        let action =
                                            sessions.as_mut().unwrap().click(cols, rows, mx, my);
                                        match action {
                                            SessionAction::None => {}
                                            SessionAction::Redraw => {
                                                let st = sessions.as_ref().unwrap();
                                                write_stdout(&st.overlay().render(cols, rows));
                                            }
                                            SessionAction::Close => {
                                                sessions = None;
                                                server_out
                                                    .extend(encode_frame(&ClientMessage::Refresh));
                                            }
                                            SessionAction::Switch { name, path } => {
                                                outcome = if remote {
                                                    Outcome::RemoteWorkspace(name)
                                                } else {
                                                    Outcome::Switch(path)
                                                };
                                                break 'events;
                                            }
                                            SessionAction::Revive(name) => {
                                                outcome = if remote {
                                                    Outcome::RemoteWorkspace(name)
                                                } else {
                                                    Outcome::ReviveWorkspace(name)
                                                };
                                                break 'events;
                                            }
                                            SessionAction::SetDefault(name) => {
                                                let st = sessions.as_mut().unwrap();
                                                st.set_default(&name);
                                                write_stdout(&st.overlay().render(cols, rows));
                                            }
                                            SessionAction::KillCurrent
                                            | SessionAction::Kill { .. } => {}
                                        }
                                    }
                                    MouseKind::Click if rename.is_some() => {
                                        let (input, target) = rename.as_mut().unwrap();
                                        let overlay = input.overlay();
                                        let footer = overlay.footer_key_at(cols, rows, mx, my);
                                        if !overlay.contains(cols, rows, mx, my)
                                            || footer == Some("esc")
                                        {
                                            rename = None;
                                            server_out
                                                .extend(encode_frame(&ClientMessage::Refresh));
                                        } else if footer == Some("enter")
                                            && matches!(target, RenameTarget::NewWorkspace)
                                        {
                                            create_workspace = submitted_workspace_name(input);
                                            if create_workspace.is_none() {
                                                write_sync_frame(
                                                    &input.overlay().render(cols, rows),
                                                );
                                            }
                                        }
                                    }
                                    MouseKind::Click if matches!(view, Some(View::Inbox(_))) => {
                                        input_inbox(
                                            &mut view,
                                            &mut server_out,
                                            cols,
                                            rows,
                                            |inbox, out| {
                                                inbox.pointer((cols, rows), mx, my, None, out)
                                            },
                                        );
                                    }
                                    MouseKind::Click if view.is_some() => {
                                        let action = match view.as_mut() {
                                            Some(View::Observatory(observatory)) => {
                                                observatory.click(cols, rows, mx, my)
                                            }
                                            _ => ObservatoryAction::None,
                                        };
                                        apply_observatory_action(
                                            action,
                                            &mut view,
                                            &mut server_out,
                                            cols,
                                            rows,
                                        );
                                    }
                                    MouseKind::Click if task.is_some() => {
                                        // New Task: a click outside its box cancels;
                                        // clicks inside are ignored (typing works).
                                        let outside = task
                                            .as_ref()
                                            .map(|t| {
                                                !t.pending
                                                    && !t.overlay().contains(cols, rows, mx, my)
                                            })
                                            .unwrap_or(false);
                                        if outside {
                                            task = None;
                                            server_out
                                                .extend(encode_frame(&ClientMessage::Refresh));
                                        }
                                    }
                                    MouseKind::Click => {
                                        combined_link.clicked(std::time::Instant::now());
                                        server_out.extend(encode_frame(&ClientMessage::Mouse {
                                            x: mx,
                                            y: my,
                                            kind,
                                        }));
                                    }
                                    MouseKind::RightClick => {
                                        if view.is_none()
                                            && task.is_none()
                                            && close_confirm.is_none()
                                            && menu.is_none()
                                            && rename.is_none()
                                            && sessions.is_none()
                                            && machines.is_none()
                                            && taskman.is_none()
                                            && agentman.is_none()
                                            && settings.is_none()
                                            && about.is_none()
                                            && new_project.is_none()
                                            && projectman.is_none()
                                        {
                                            server_out.extend(encode_frame(
                                                &ClientMessage::Mouse { x: mx, y: my, kind },
                                            ));
                                        }
                                    }
                                    // Drags are deduped by cell like hover so
                                    // they don't flood the socket.
                                    MouseKind::Drag => {
                                        if view.is_some()
                                            || task.is_some()
                                            || close_confirm.is_some()
                                            || menu.is_some()
                                            || rename.is_some()
                                            || sessions.is_some()
                                            || machines.is_some()
                                            || taskman.is_some()
                                            || agentman.is_some()
                                            || settings.is_some()
                                            || about.is_some()
                                            || new_project.is_some()
                                            || projectman.is_some()
                                            || last_drag == Some((mx, my))
                                        {
                                            continue;
                                        }
                                        last_drag = Some((mx, my));
                                        server_out.extend(encode_frame(&ClientMessage::Mouse {
                                            x: mx,
                                            y: my,
                                            kind,
                                        }));
                                    }
                                    // Wheel + release go to the server (scroll
                                    // or app passthrough) unless an overlay is
                                    // capturing the mouse.
                                    MouseKind::WheelUp | MouseKind::WheelDown
                                        if taskman.is_some() =>
                                    {
                                        let tv = taskman.as_mut().unwrap();
                                        let key: &[u8] = if kind == MouseKind::WheelUp {
                                            b"k"
                                        } else {
                                            b"j"
                                        };
                                        if tv.handle(key, cols, rows) == TaskAction::Redraw {
                                            for request in tv.requests() {
                                                server_out.extend(encode_frame(&request));
                                            }
                                            write_stdout(&tv.render(cols, rows));
                                        }
                                    }
                                    MouseKind::WheelUp | MouseKind::WheelDown
                                        if agentman.is_some() =>
                                    {
                                        let av = agentman.as_mut().unwrap();
                                        let key: &[u8] = if kind == MouseKind::WheelUp {
                                            b"k"
                                        } else {
                                            b"j"
                                        };
                                        if av.handle(key, cols, rows) == AgentsAction::Redraw {
                                            write_stdout(&av.render(cols, rows));
                                        }
                                    }
                                    MouseKind::WheelUp | MouseKind::WheelDown
                                        if settings.is_some() =>
                                    {
                                        let view = settings.as_mut().unwrap();
                                        if view.wheel(
                                            kind == MouseKind::WheelDown,
                                            cols,
                                            rows,
                                            mx,
                                            my,
                                        ) == SettingsAction::Redraw
                                        {
                                            write_stdout(&view.render(cols, rows));
                                        }
                                    }
                                    MouseKind::WheelUp | MouseKind::WheelDown
                                        if about.is_some() => {}
                                    MouseKind::WheelUp | MouseKind::WheelDown
                                        if matches!(view, Some(View::Inbox(_))) =>
                                    {
                                        input_inbox(
                                            &mut view,
                                            &mut server_out,
                                            cols,
                                            rows,
                                            |inbox, out| {
                                                inbox.pointer(
                                                    (cols, rows),
                                                    mx,
                                                    my,
                                                    Some(kind == MouseKind::WheelDown),
                                                    out,
                                                )
                                            },
                                        );
                                    }
                                    MouseKind::WheelUp | MouseKind::WheelDown if view.is_some() => {
                                        let key: &[u8] = if kind == MouseKind::WheelUp {
                                            b"k"
                                        } else {
                                            b"j"
                                        };
                                        let action = match view.as_mut() {
                                            Some(View::Observatory(observatory)) => {
                                                observatory.handle(key, cols, rows)
                                            }
                                            _ => ObservatoryAction::None,
                                        };
                                        apply_observatory_action(
                                            action,
                                            &mut view,
                                            &mut server_out,
                                            cols,
                                            rows,
                                        );
                                    }
                                    MouseKind::WheelUp
                                    | MouseKind::WheelLeft
                                    | MouseKind::WheelRight
                                    | MouseKind::WheelDown
                                    | MouseKind::Release => {
                                        last_drag = None;
                                        if view.is_none()
                                            && task.is_none()
                                            && close_confirm.is_none()
                                            && menu.is_none()
                                            && rename.is_none()
                                            && sessions.is_none()
                                            && machines.is_none()
                                            && taskman.is_none()
                                            && agentman.is_none()
                                            && settings.is_none()
                                            && about.is_none()
                                            && new_project.is_none()
                                            && projectman.is_none()
                                        {
                                            server_out.extend(encode_frame(
                                                &ClientMessage::Mouse { x: mx, y: my, kind },
                                            ));
                                        }
                                    }
                                }
                            }
                            let (focus, cleaned) = strip_focus_events(&passthrough);
                            passthrough = cleaned;
                            if let Some(focused) = focus {
                                terminal_focused = focused;
                            }
                            if focus == Some(true) {
                                server_out.extend(encode_frame(&ClientMessage::FocusGained));
                            } else if focus == Some(false) {
                                last_hover = None;
                                server_out.extend(encode_frame(&ClientMessage::FocusLost));
                            }
                            if passthrough.is_empty() {
                                continue; // pure mouse read; nothing to key-process
                            }
                            let before_keys = keyboard_input;
                            let prefix_keys =
                                keyboard_input.legacy_keys(&passthrough, Some(prefix));
                            let overlay_open = close_confirm.is_some()
                                || menu.is_some()
                                || view.is_some()
                                || task.is_some()
                                || rename.is_some()
                                || sessions.is_some()
                                || machines.is_some()
                                || taskman.is_some()
                                || agentman.is_some()
                                || settings.is_some()
                                || about.is_some()
                                || new_project.is_some()
                                || projectman.is_some();
                            let mut overlay_keyboard = before_keys;
                            let legacy = if overlay_open {
                                overlay_keyboard.legacy_keys(&prefix_keys, None)
                            } else {
                                std::borrow::Cow::Borrowed(prefix_keys.as_ref())
                            };
                            let chunk = legacy.as_ref();
                            if let Some((_, message)) = close_confirm.take() {
                                if chunk
                                    .iter()
                                    .any(|key| matches!(key, b'y' | b'Y' | b'\r' | b'\n'))
                                {
                                    server_out.extend(encode_frame(&message));
                                }
                                server_out.extend(encode_frame(&ClientMessage::Refresh));
                                continue;
                            }
                            if let Some(machine_view) = &mut machines {
                                match machine_view.handle(chunk) {
                                    machines::MachineAction::Redraw => {
                                        machine_view.repaint(cols, rows, &mut server_out)
                                    }
                                    machines::MachineAction::None => {}
                                    machines::MachineAction::Close => {
                                        machines = None;
                                        server_out.extend(encode_frame(&ClientMessage::Refresh));
                                    }
                                    machines::MachineAction::Connect(profile) => {
                                        outcome = Outcome::Machine(profile);
                                        break 'events;
                                    }
                                    machines::MachineAction::Local if remote => {
                                        outcome = Outcome::LocalMachine;
                                        break 'outer;
                                    }
                                    machines::MachineAction::Local => {
                                        machines = None;
                                        server_out.extend(encode_frame(&ClientMessage::Refresh));
                                    }
                                }
                                continue;
                            }
                            let mut chunk = chunk;
                            if menu.is_none()
                                && view.is_none()
                                && task.is_none()
                                && rename.is_none()
                                && sessions.is_none()
                                && machines.is_none()
                                && taskman.is_none()
                                && agentman.is_none()
                                && settings.is_none()
                                && about.is_none()
                                && new_project.is_none()
                                && projectman.is_none()
                            {
                                if let Some(rest) = begin_quick_actions(
                                    chunk,
                                    prefix,
                                    &mut prefix_state,
                                    &mut server_out,
                                ) {
                                    let ms = MenuState::quick_actions(&cfg.bindings);
                                    server_out.extend(encode_frame(&ClientMessage::WorkspaceState));
                                    write_stdout(&menu::render_menu(
                                        &ms, cols, rows, status_top, prefix,
                                    ));
                                    menu = Some(ms);
                                    chunk = rest;
                                }
                            }
                            let mut menu_keyboard = if overlay_open {
                                before_keys
                            } else {
                                Default::default()
                            };
                            let menu_keys = if menu.is_some() {
                                menu_keyboard.legacy_keys(chunk, None)
                            } else {
                                std::borrow::Cow::Borrowed(chunk)
                            };
                            chunk = menu_keys.as_ref();
                            if menu.as_ref().is_some_and(|ms| {
                                ms.palette
                                    .as_ref()
                                    .is_some_and(|palette| !palette.searching())
                            }) && chunk.first() == Some(&prefix)
                            {
                                // Reuse literal-prefix decoding, including any keys in this read.
                                menu = None;
                                prefix_state.pending = true;
                                prefix_state.outer_pending = prefix_state.nested;
                                server_out.extend(encode_frame(&ClientMessage::Refresh));
                            }
                            if let Some(palette) = menu.as_mut().and_then(|ms| ms.palette.as_mut())
                            {
                                let was_searching = palette.searching();
                                if let Some(rest) = palette.prepare_keys(chunk, &cfg.bindings) {
                                    chunk = rest;
                                    if !was_searching && palette.searching() {
                                        server_out.extend(encode_frame(&ClientMessage::Refresh));
                                    }
                                } else {
                                    // A shortcut uses precisely the same configured binding path.
                                    menu = None;
                                    prefix_state.pending = true;
                                    prefix_state.outer_pending = prefix_state.nested;
                                    server_out.extend(encode_frame(&ClientMessage::Refresh));
                                }
                            }
                            if let Some(ms) = &mut menu {
                                // The menu captures keys: arrows/hjkl navigate,
                                // Enter runs, Esc/q closes.
                                match handle_menu_keys(chunk, ms) {
                                    MenuKeys::Redraw => {
                                        write_stdout(&menu::render_menu(
                                            ms, cols, rows, status_top, prefix,
                                        ));
                                    }
                                    MenuKeys::Switched => {
                                        // A different menu (different box size):
                                        // erase via repaint, composite the new
                                        // box when the frame arrives.
                                        server_out.extend(encode_frame(&ClientMessage::Refresh));
                                    }
                                    MenuKeys::Close => {
                                        menu = None;
                                        server_out.extend(encode_frame(&ClientMessage::Refresh));
                                    }
                                    MenuKeys::Run { consumed } => {
                                        let mut tail = chunk[consumed..].to_vec();
                                        tail.append(&mut key_pending);
                                        key_pending = tail;
                                        let action = ms.action();
                                        tab_move_ask = match action {
                                            MenuAction::MoveTabTo => Some(false),
                                            MenuAction::MoveClickedTabTo => Some(true),
                                            _ => None,
                                        };
                                        combined_pick = ms.external_at(ms.sel).zip(ms.project());
                                        // That id belongs to another host.
                                        let project =
                                            ms.project().filter(|_| combined_pick.is_none());
                                        menu = None;
                                        server_out.extend(encode_frame(&ClientMessage::Refresh));
                                        match run_menu_action(
                                            action,
                                            project,
                                            confirm_close,
                                            confirm_tab_close,
                                            &mut server_out,
                                            &mut tasks_pending,
                                            &mut agents_pending,
                                        ) {
                                            Surface::None => {}
                                            Surface::Task => {
                                                task = Some(TaskInput::new());
                                                server_out
                                                    .extend(encode_frame(&ClientMessage::Suggest));
                                            }
                                            Surface::Rename => {
                                                rename = Some((
                                                    LineInput::new("Rename tab"),
                                                    RenameTarget::Window,
                                                ))
                                            }
                                            Surface::NewWorkspace => {
                                                rename = Some((
                                                    LineInput::new("New Workspace - enter a name"),
                                                    RenameTarget::NewWorkspace,
                                                ));
                                            }
                                            Surface::RenameSession => {
                                                rename = Some((
                                                    LineInput::with_text(
                                                        "Rename Workspace",
                                                        session_name.clone(),
                                                    ),
                                                    RenameTarget::Session,
                                                ))
                                            }
                                            Surface::ChangeProjectDirectory(project) => {
                                                directory_project_pending = Some(project);
                                                server_out.extend(encode_frame(
                                                    &ClientMessage::WorkspaceState,
                                                ));
                                            }
                                            Surface::OverwatchChoose(index) => {
                                                if let Some(message) =
                                                    crate::overwatch::choose_provider(
                                                        &overwatch_state,
                                                        index,
                                                    )
                                                {
                                                    server_out.extend(encode_frame(&message));
                                                }
                                            }
                                            Surface::OverwatchPicker(action) => {
                                                overwatch_picker.action(
                                                    action,
                                                    &overwatch_state,
                                                    &mut menu,
                                                    &mut rename,
                                                    &mut server_out,
                                                );
                                            }
                                            Surface::RenameProject(project) => {
                                                rename = Some((
                                                    LineInput::new("Rename Project"),
                                                    RenameTarget::Project(project),
                                                ))
                                            }
                                            Surface::Sessions => {
                                                if remote {
                                                    sessions_pending = true;
                                                    server_out.extend(encode_frame(
                                                        &ClientMessage::WorkspaceList,
                                                    ));
                                                } else {
                                                    sessions =
                                                        Some(SessionsState::open(&sock_path));
                                                }
                                            }
                                            Surface::Settings => {
                                                settings_pending = true;
                                            }
                                            Surface::Inbox => {
                                                let inbox = inbox::InboxView::open(&mut server_out);
                                                write_stdout(&inbox.render(cols, rows));
                                                view = Some(View::Inbox(Box::new(inbox)));
                                            }
                                            Surface::About => {
                                                tasks_pending = false;
                                                agents_pending = false;
                                                settings_pending = false;
                                                projects_pending = false;
                                                about = Some(AboutView::new());
                                            }
                                            Surface::Projects => {
                                                projects_pending = true;
                                            }
                                            surface @ (Surface::NewProject
                                            | Surface::CloneProject) => {
                                                actions::open_project_flow(
                                                    &mut new_project,
                                                    &mut clone_parked,
                                                    remote,
                                                    matches!(surface, Surface::CloneProject),
                                                    can_clone,
                                                    &mut server_out,
                                                );
                                            }
                                            Surface::Confirm(message) => {
                                                let overlay = close_confirmation(&message);
                                                write_stdout(&overlay.render(cols, rows));
                                                close_confirm = Some((overlay, *message));
                                            }
                                            Surface::Detach => {
                                                server_out
                                                    .extend(encode_frame(&ClientMessage::Detach));
                                                let _ = flush(&mut stream, &mut server_out);
                                                break 'outer;
                                            }
                                        }
                                    }
                                    MenuKeys::None => {}
                                }
                                continue;
                            }
                            if let Some(st) = &mut sessions {
                                // Typing always filters by Workspace name.
                                // Arrows move through matches, Enter switches,
                                // Ctrl-G x kills, and Escape closes.
                                match st.handle(chunk) {
                                    SessionAction::None => {}
                                    SessionAction::Redraw => {
                                        write_stdout(&st.overlay().render(cols, rows));
                                    }
                                    SessionAction::Close => {
                                        sessions = None;
                                        server_out.extend(encode_frame(&ClientMessage::Refresh));
                                    }
                                    SessionAction::Switch { name, path } => {
                                        outcome = if remote {
                                            Outcome::RemoteWorkspace(name)
                                        } else {
                                            Outcome::Switch(path)
                                        };
                                        break 'events;
                                    }
                                    SessionAction::Revive(name) => {
                                        outcome = if remote {
                                            Outcome::RemoteWorkspace(name)
                                        } else {
                                            Outcome::ReviveWorkspace(name)
                                        };
                                        break 'events;
                                    }
                                    SessionAction::SetDefault(name) => {
                                        st.set_default(&name);
                                        write_stdout(&st.overlay().render(cols, rows));
                                    }
                                    SessionAction::KillCurrent => {
                                        // Killing the Workspace we are on: the
                                        // server EOF then ends this client.
                                        server_out.extend(encode_frame(&ClientMessage::KillServer));
                                        sessions = None;
                                    }
                                    SessionAction::Kill { index, path } => {
                                        let _ = kill_server(&path);
                                        st.mark_stopped(index);
                                        write_stdout(&st.overlay().render(cols, rows));
                                    }
                                }
                                continue;
                            }
                            // Modal key routing checks taskman before agentman,
                            // the same order every render path uses - the keys
                            // must always drive the modal that is on top.
                            if taskman.is_some() {
                                let action = taskman.as_mut().unwrap().handle(chunk, cols, rows);
                                apply_task_action(
                                    action,
                                    &mut taskman,
                                    &mut server_out,
                                    cols,
                                    rows,
                                );
                                continue;
                            }
                            if agentman.is_some() {
                                let action = agentman.as_mut().unwrap().handle(chunk, cols, rows);
                                apply_agents_action(
                                    action,
                                    &mut agentman,
                                    &mut server_out,
                                    cols,
                                    rows,
                                );
                                continue;
                            }
                            if settings.is_some() {
                                let action = settings.as_mut().unwrap().handle(chunk, cols, rows);
                                let handoff = apply_settings_action(
                                    action,
                                    &mut settings,
                                    &mut server_out,
                                    cols,
                                    rows,
                                );
                                if let Some(next) = handoff {
                                    server_out.extend(encode_frame(&ClientMessage::Detach));
                                    let _ = flush(&mut stream, &mut server_out);
                                    outcome = next;
                                    break 'outer;
                                }
                                continue;
                            }
                            if about.is_some() {
                                let action = about.as_ref().unwrap().handle(chunk);
                                if apply_about_action(action, &mut about, &mut server_out) {
                                    server_out.extend(encode_frame(&ClientMessage::Detach));
                                    let _ = flush(&mut stream, &mut server_out);
                                    outcome = Outcome::Update;
                                    break 'outer;
                                }
                                continue;
                            }
                            if new_project.is_some() {
                                let action = new_project.as_mut().unwrap().handle(chunk);
                                apply_new_project_action(
                                    action,
                                    &mut new_project,
                                    &mut clone_parked,
                                    &mut project_create_pending,
                                    &mut server_out,
                                    cols,
                                    rows,
                                );
                                continue;
                            }
                            if projectman.is_some() {
                                let action = projectman.as_mut().unwrap().handle(chunk);
                                apply_project_action(
                                    action,
                                    &mut projectman,
                                    &mut new_project,
                                    &mut rename,
                                    &mut server_out,
                                    (cols, rows),
                                    actions::ProjectFlow {
                                        remote,
                                        parked: &mut clone_parked,
                                        can_clone,
                                    },
                                );
                                continue;
                            }
                            if matches!(view, Some(View::Inbox(_))) {
                                input_inbox(
                                    &mut view,
                                    &mut server_out,
                                    cols,
                                    rows,
                                    |inbox, out| inbox.key(chunk, cols, rows, out),
                                );
                                continue;
                            }
                            if view.is_some() {
                                let action = match view.as_mut() {
                                    Some(View::Observatory(observatory)) => {
                                        observatory.handle(chunk, cols, rows)
                                    }
                                    _ => ObservatoryAction::None,
                                };
                                apply_observatory_action(
                                    action,
                                    &mut view,
                                    &mut server_out,
                                    cols,
                                    rows,
                                );
                                continue;
                            }
                            if let Some((ri, target)) = &mut rename {
                                // The rename input captures keys: edit, Enter
                                // applies, Esc/Ctrl-C cancels.
                                let old_rect = ri.overlay().geometry(cols, rows);
                                let mut close = false;
                                let mut index = 0;
                                while index < chunk.len() {
                                    let (key, used) = decode_key(chunk, index);
                                    index += used.max(1);
                                    match key {
                                        LineKey::Escape | LineKey::Cancel => {
                                            close = true;
                                            break;
                                        }
                                        LineKey::Enter => {
                                            let msg = match target {
                                                RenameTarget::NewWorkspace => {
                                                    create_workspace = submitted_workspace_name(ri);
                                                    break;
                                                }
                                                RenameTarget::Window => {
                                                    ClientMessage::RenameWindow {
                                                        name: ri.buf.clone(),
                                                    }
                                                }
                                                RenameTarget::Session => {
                                                    ClientMessage::RenameSession {
                                                        name: ri.buf.clone(),
                                                    }
                                                }
                                                RenameTarget::OverwatchModel { request }
                                                | RenameTarget::OverwatchEffort { request } => {
                                                    let request = *request;
                                                    let effort = matches!(
                                                        target,
                                                        RenameTarget::OverwatchEffort { .. }
                                                    );
                                                    overwatch_picker.submit_custom(
                                                        request,
                                                        effort,
                                                        ri.buf.clone(),
                                                        &overwatch_state,
                                                        &mut menu,
                                                        &mut server_out,
                                                    );
                                                    close = true;
                                                    break;
                                                }
                                                RenameTarget::Project(project) => {
                                                    ClientMessage::ProjectRename {
                                                        project: *project,
                                                        name: ri.buf.clone(),
                                                    }
                                                }
                                            };
                                            server_out.extend(encode_frame(&msg));
                                            close = true;
                                            break;
                                        }
                                        key => {
                                            ri.edit(key);
                                        }
                                    }
                                }
                                if close {
                                    rename = None;
                                    server_out.extend(encode_frame(&ClientMessage::Refresh));
                                } else {
                                    let overlay = ri.overlay();
                                    let rect = overlay.geometry(cols, rows);
                                    if rect.w < old_rect.w || rect.h < old_rect.h {
                                        // The smaller centered dialog exposes Pane cells.
                                        // Repaint them together with the new overlay.
                                        server_out.extend(encode_frame(&ClientMessage::Refresh));
                                    } else {
                                        write_sync_frame(&overlay.render(cols, rows));
                                    }
                                }
                                continue;
                            }
                            if let Some(ti) = &mut task {
                                match ti.handle_input(chunk) {
                                    task::InputAction::Cancel => {
                                        task = None;
                                        server_out.extend(encode_frame(&ClientMessage::Refresh));
                                    }
                                    task::InputAction::Submit => {
                                        if let Some(msg) = submit_task(ti) {
                                            ti.pending = matches!(
                                                msg,
                                                ClientMessage::NewTask { .. }
                                                    | ClientMessage::SaveTask { .. }
                                            );
                                            ti.error = None;
                                            server_out.extend(encode_frame(&msg));
                                        }
                                        write_stdout(&ti.overlay().render(cols, rows));
                                    }
                                    task::InputAction::Redraw => {
                                        write_stdout(&ti.overlay().render(cols, rows))
                                    }
                                }
                                continue;
                            }
                            // Process one armed shortcut before revisiting its tail. A later
                            // prefix in the same read must enter the same picker as a new read.
                            let command_chunk = if (prefix_state.pending
                                || prefix_state.outer_pending)
                                && !chunk.is_empty()
                            {
                                let mut tail = chunk[1..].to_vec();
                                tail.append(&mut key_pending);
                                key_pending = tail;
                                &chunk[..1]
                            } else {
                                chunk
                            };
                            match process_input_with_bindings(
                                command_chunk,
                                prefix,
                                confirm_close,
                                confirm_tab_close,
                                &cfg.bindings,
                                &mut prefix_state,
                                &mut server_out,
                            ) {
                                Action::Detach => {
                                    // Detach requested: send it, best-effort flush, exit.
                                    server_out.extend(encode_frame(&ClientMessage::Detach));
                                    let _ = flush(&mut stream, &mut server_out);
                                    break 'outer;
                                }
                                Action::ToggleOverlay => {
                                    let ti = TaskInput::new();
                                    write_stdout(&ti.overlay().render(cols, rows));
                                    task = Some(ti);
                                    // Fetch /project completions in the background.
                                    server_out.extend(encode_frame(&ClientMessage::Suggest));
                                }
                                Action::Observatory => {
                                    server_out.extend(encode_frame(&ClientMessage::Command(
                                        Command::Observatory,
                                    )));
                                }
                                Action::Tasks => {
                                    tasks_pending = true;
                                    server_out.extend(encode_frame(&ClientMessage::Tasks));
                                }
                                Action::Agents => {
                                    // Ask the server for the agents snapshot;
                                    // the modal opens when the reply arrives.
                                    agents_pending = true;
                                    server_out.extend(encode_frame(&ClientMessage::Agents));
                                }
                                Action::Rename => {
                                    let ri = LineInput::new("Rename tab");
                                    write_stdout(&ri.overlay().render(cols, rows));
                                    rename = Some((ri, RenameTarget::Window));
                                }
                                Action::RenameSession => {
                                    let ri = LineInput::with_text(
                                        "Rename Workspace",
                                        session_name.clone(),
                                    );
                                    write_stdout(&ri.overlay().render(cols, rows));
                                    rename = Some((ri, RenameTarget::Session));
                                }
                                Action::Menu => {
                                    let ms = MenuState::open(0);
                                    write_stdout(&menu::render_menu(
                                        &ms, cols, rows, status_top, prefix,
                                    ));
                                    menu = Some(ms);
                                }
                                Action::Sessions => {
                                    if remote {
                                        sessions_pending = true;
                                        server_out
                                            .extend(encode_frame(&ClientMessage::WorkspaceList));
                                    } else {
                                        let st = SessionsState::open(&sock_path);
                                        write_stdout(&st.overlay().render(cols, rows));
                                        sessions = Some(st);
                                    }
                                }
                                Action::Settings => {
                                    settings_pending = true;
                                    server_out.extend(encode_frame(&ClientMessage::Settings));
                                }
                                Action::Projects => {
                                    projects_pending = true;
                                    server_out.extend(encode_frame(&ClientMessage::WorkspaceState));
                                }
                                Action::NewProject => {
                                    actions::open_project_flow(
                                        &mut new_project,
                                        &mut clone_parked,
                                        remote,
                                        false,
                                        can_clone,
                                        &mut server_out,
                                    );
                                    if let Some(view) = &new_project {
                                        write_stdout(&view.overlay().render(cols, rows));
                                    }
                                }
                                Action::CloseWorkspace => {
                                    server_out.extend(encode_frame(&ClientMessage::KillServer));
                                }
                                Action::Confirm(command) => {
                                    let message = ClientMessage::Command(command);
                                    let overlay = close_confirmation(&message);
                                    write_stdout(&overlay.render(cols, rows));
                                    close_confirm = Some((overlay, message));
                                }
                                Action::None => {}
                            }
                        } else if n == 0 {
                            break 'outer;
                        } else {
                            let e = std::io::Error::last_os_error();
                            match e.kind() {
                                std::io::ErrorKind::WouldBlock => break,
                                std::io::ErrorKind::Interrupted => continue,
                                _ => break 'outer,
                            }
                        }
                    }
                    service_server_output(
                        poll.registry(),
                        &mut stream,
                        &mut server_out,
                        &mut server_write_interest,
                    )?;
                }
                WINCH if ev.is_readable() => {
                    // Drain the self-pipe, then report the new size to the server.
                    let mut b = [0u8; 64];
                    loop {
                        let n = unsafe {
                            libc::read(winch_fd, b.as_mut_ptr() as *mut libc::c_void, b.len())
                        };
                        if n <= 0 {
                            break;
                        }
                    }
                    let (nc, nr) = tty_size(libc::STDOUT_FILENO);
                    cols = nc;
                    rows = nr;
                    // Local overlays follow the terminal immediately; the
                    // server hears one settled size per gesture (flushed
                    // below the event loop) instead of every intermediate one.
                    resizes.note((cols, rows), std::time::Instant::now());
                    if let Some(v) = &machines {
                        write_stdout(&v.render(cols, rows));
                    } else if let Some(v) = &view {
                        write_stdout(&v.render(cols, rows));
                    } else if let Some(ti) = &task {
                        write_stdout(&ti.overlay().render(cols, rows));
                    } else if let Some((overlay, _)) = &close_confirm {
                        write_stdout(&overlay.render(cols, rows));
                    } else if let Some((ri, _)) = &rename {
                        write_stdout(&ri.overlay().render(cols, rows));
                    } else if let Some(st) = &sessions {
                        write_stdout(&st.overlay().render(cols, rows));
                    } else if let Some(tv) = &taskman {
                        write_stdout(&tv.render(cols, rows));
                    } else if let Some(av) = &agentman {
                        write_stdout(&av.render(cols, rows));
                    } else if let Some(settings) = &settings {
                        write_stdout(&settings.render(cols, rows));
                    } else if let Some(about) = &about {
                        write_stdout(&about.render(cols, rows));
                    } else if let Some(view) = &new_project {
                        write_stdout(&view.overlay().render(cols, rows));
                    } else if let Some(projects) = &projectman {
                        write_stdout(&projects.overlay().render(cols, rows));
                    } else if let Some(ms) = &menu {
                        write_stdout(&menu::render_menu(ms, cols, rows, status_top, prefix));
                    }
                    service_server_output(
                        poll.registry(),
                        &mut stream,
                        &mut server_out,
                        &mut server_write_interest,
                    )?;
                }
                SERVER => {
                    if ev.is_readable() {
                        let mut buf = [0u8; 16384];
                        let mut messages = Vec::new();
                        let mut disconnect = None;
                        loop {
                            match stream.read(&mut buf) {
                                Ok(0) => {
                                    disconnect =
                                        Some(server_disconnect_error("server connection", None));
                                    break;
                                }
                                Ok(n) => {
                                    decoder.push(&buf[..n]);
                                    drain_server_messages(&mut decoder, &mut messages).map_err(
                                        |error| {
                                            std::io::Error::new(
                                                std::io::ErrorKind::InvalidData,
                                                format!("invalid server frame: {error:?}"),
                                            )
                                        },
                                    )?;
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                Err(error) => {
                                    disconnect = Some(server_disconnect_error(
                                        "server connection",
                                        Some(error),
                                    ));
                                    break;
                                }
                            }
                        }
                        // All render ops of this batch plus the overlay
                        // repaint go out as ONE synchronized write: separate
                        // writes let the terminal render pane bytes over the
                        // overlay for a visible flicker frame.
                        let mut frame: Vec<u8> = Vec::new();
                        let mut menu_opened = false;
                        let mut theme_changed = false;
                        for message in messages {
                            match message {
                                ServerMessage::MachineNavigation { local } => {
                                    if local && remote {
                                        outcome = Outcome::LocalMachine;
                                        break 'outer;
                                    }
                                    if local {
                                        if machines.take().is_some() {
                                            server_out
                                                .extend(encode_frame(&ClientMessage::Refresh));
                                        }
                                    } else if machines.is_none() {
                                        menu = None;
                                        machines = Some(machines::MachinesView::open(
                                            machine_waker.clone(),
                                            options,
                                            remote_name.as_deref(),
                                            None,
                                        ));
                                        frame.extend_from_slice(
                                            &machines.as_ref().unwrap().render(cols, rows),
                                        );
                                    }
                                }
                                ServerMessage::RenderOps(ops) => {
                                    if wait_for_destination && !ops.is_empty() {
                                        // Keystrokes entered before the new Workspace appears
                                        // belong to the transition, never its foreground Pane.
                                        // SAFETY: stdin is our live, raw attach terminal.
                                        unsafe {
                                            libc::tcflush(stdin_fd, libc::TCIFLUSH);
                                        }
                                        wait_for_destination = false;
                                    }
                                    frame.extend_from_slice(&ops);
                                }
                                ServerMessage::Bell => write_stdout(b"\x07"),
                                ServerMessage::Chime {
                                    kind,
                                    sound,
                                    file,
                                    pane_active,
                                } => {
                                    if chime::should_sound(kind, pane_active, terminal_focused)
                                        && chime::play(kind, sound, &file) == chime::Playback::Bell
                                    {
                                        write_stdout(b"\x07");
                                    }
                                }
                                ServerMessage::WindowTitle { title } => {
                                    let title = sanitize_terminal_title(&title);
                                    write_stdout(format!("\x1b]0;{title}\x07").as_bytes());
                                }
                                ServerMessage::Suggestions {
                                    projects,
                                    agents,
                                    launch,
                                    active_project,
                                    project_roots,
                                } => {
                                    if let Some(ti) = &mut task {
                                        ti.projects = projects;
                                        ti.agents = agents;
                                        ti.launch = launch;
                                        ti.active_project = active_project;
                                        ti.project_roots = project_roots;
                                        write_stdout(&ti.overlay().render(cols, rows));
                                    }
                                }
                                ServerMessage::WorkspaceRenameFailed { .. } => {
                                    write_stdout(b"\x07")
                                }
                                ServerMessage::SessionRenamed { name } => {
                                    if uniterm_proto::validate_workspace_name(&name).is_err() {
                                        continue;
                                    }
                                    combined.renamed(&origin, combined_link.host.as_deref(), &name);
                                    if combined_link.host.is_some() {
                                        combined_link.host(&name);
                                    }
                                    if remote {
                                        remote_name = Some(name.clone());
                                        if let Some(view) = &mut machines {
                                            view.remote_workspace_renamed(&name);
                                            server_out
                                                .extend(encode_frame(&ClientMessage::Refresh));
                                        }
                                    }
                                    sock_path = sock_path.with_file_name(format!("{name}.sock"));
                                    session_name = name;
                                }
                                ServerMessage::NestedInput { enabled } => {
                                    if prefix_state.nested != enabled {
                                        prefix_state = PrefixState {
                                            nested: enabled,
                                            ..PrefixState::default()
                                        };
                                    }
                                }
                                ServerMessage::Detached | ServerMessage::Exited => break 'outer,
                                // Info is only sent in response to ListInfo (the
                                // ls/query path), never during an attach.
                                ServerMessage::Info { .. } => {}
                                ServerMessage::InboxProjects {
                                    request,
                                    active,
                                    projects,
                                } => {
                                    if let Some(View::Inbox(inbox)) = &mut view {
                                        if inbox.channels(
                                            request,
                                            active,
                                            projects,
                                            &mut server_out,
                                        ) {
                                            write_stdout(&inbox.render(cols, rows));
                                        }
                                    }
                                }
                                ServerMessage::InboxThreadPage {
                                    request,
                                    project,
                                    posts,
                                    parents,
                                    status,
                                    notice,
                                } => {
                                    if let Some(View::Inbox(inbox)) = &mut view {
                                        inbox.page_parents(request, project, parents);
                                        if inbox.page(
                                            request,
                                            project,
                                            posts,
                                            status,
                                            notice,
                                            &mut server_out,
                                        ) {
                                            write_stdout(&inbox.render(cols, rows));
                                        }
                                    }
                                }
                                ServerMessage::InboxDelta {
                                    request,
                                    project,
                                    delta,
                                    notice,
                                } => {
                                    if let Some(View::Inbox(inbox)) = &mut view {
                                        if inbox.delta(
                                            request,
                                            project,
                                            delta,
                                            notice,
                                            &mut server_out,
                                        ) {
                                            write_stdout(&inbox.render(cols, rows));
                                        }
                                    }
                                }
                                ServerMessage::InboxPage {
                                    request,
                                    project,
                                    posts,
                                    status,
                                    notice,
                                } => {
                                    if let Some(View::Inbox(inbox)) = &mut view {
                                        if inbox.page(
                                            request,
                                            project,
                                            posts,
                                            status,
                                            notice,
                                            &mut server_out,
                                        ) {
                                            write_stdout(&inbox.render(cols, rows));
                                        }
                                    }
                                }
                                ServerMessage::InboxProjectRemoved { project } => {
                                    if let Some(View::Inbox(inbox)) = &mut view {
                                        if inbox.project_removed(project, &mut server_out) {
                                            write_stdout(&inbox.render(cols, rows));
                                        }
                                    }
                                }
                                ServerMessage::Fleet { entries } => {
                                    if let Some(View::Observatory(observatory)) = &mut view {
                                        observatory.refresh(entries);
                                    } else if view.is_none() {
                                        view =
                                            Some(View::Observatory(ObservatoryView::new(entries)));
                                    }
                                    if let Some(View::Observatory(observatory)) = &view {
                                        write_stdout(&observatory.render(cols, rows));
                                    }
                                }
                                ServerMessage::DevServers { entries } => {
                                    if let Some(View::Observatory(observatory)) = &mut view {
                                        observatory.refresh_servers(entries);
                                        write_stdout(&observatory.render(cols, rows));
                                    }
                                }
                                ServerMessage::WaitingActed {
                                    items, accepted, ..
                                } => {
                                    if let Some(tv) = &mut taskman {
                                        tv.notice = Some(if accepted { "Response accepted" } else { "Response refused or request expired; open the pane to respond" }.into());
                                        write_stdout(&tv.render(cols, rows));
                                    }
                                    if let Some(View::Observatory(observatory)) = &mut view {
                                        observatory.refresh_waiting(items);
                                        write_stdout(&observatory.render(cols, rows));
                                    }
                                }
                                ServerMessage::Waiting { items } => {
                                    if let Some(View::Observatory(observatory)) = &mut view {
                                        observatory.refresh_waiting(items);
                                        write_stdout(&observatory.render(cols, rows));
                                    }
                                }
                                ServerMessage::OpenUrl { url } => {
                                    if open_desktop_url(&url).is_err() {
                                        write_stdout(b"\x07");
                                    }
                                }
                                ServerMessage::OpenMenu {
                                    menu: requested,
                                    x,
                                    y,
                                    width,
                                    open_up,
                                } => {
                                    let title = match requested {
                                        ChromeMenu::Tabs => "Tabs",
                                        ChromeMenu::Agents => "Agents",
                                        ChromeMenu::Workspace => "Workspace",
                                        ChromeMenu::Projects => "Projects",
                                        ChromeMenu::Project(_) => "Project",
                                    };
                                    if let Some(index) = uniterm_core::menu::MENUS
                                        .iter()
                                        .position(|menu| menu.title == title)
                                    {
                                        let state = match requested {
                                            ChromeMenu::Project(project) => {
                                                MenuState::anchored_project(
                                                    index, project, x, y, width, open_up,
                                                )
                                            }
                                            _ => MenuState::anchored(index, x, y, width, open_up),
                                        };
                                        // A later RenderOps in this read can overwrite any cell.
                                        // Compose the menu once, after the full batch.
                                        menu_opened = true;
                                        menu = Some(state);
                                    }
                                }
                                // The server's offer names the exact Tab, so the
                                // picker opens only once that is known.
                                ServerMessage::TabMoveTargets {
                                    request,
                                    source,
                                    projects,
                                    error,
                                } => {
                                    // Only the picker still waiting for this
                                    // exact offer takes it. One that was
                                    // dismissed or replaced drops the reply.
                                    if menu.as_ref().and_then(MenuState::tab_move_pending)
                                        == Some(request)
                                    {
                                        menu_opened = true;
                                        menu = Some(MenuState::tab_destinations(
                                            source.as_ref(),
                                            &projects,
                                            error,
                                        ));
                                    }
                                }
                                // A refused move changed nothing; say why.
                                ServerMessage::TabMovedToProject { error } => {
                                    if error.is_some() && menu.is_none() {
                                        menu_opened = true;
                                        menu = Some(MenuState::tab_destinations(None, &[], error));
                                    }
                                }
                                ServerMessage::OpenChromeAction { action } => match action {
                                    uniterm_proto::ChromeAction::NewTask => {
                                        let input = TaskInput::new();
                                        frame
                                            .extend_from_slice(&input.overlay().render(cols, rows));
                                        task = Some(input);
                                        server_out.extend(encode_frame(&ClientMessage::Suggest));
                                    }
                                    uniterm_proto::ChromeAction::Tasks => {
                                        tasks_pending = true;
                                        server_out.extend(encode_frame(&ClientMessage::Tasks));
                                    }
                                    uniterm_proto::ChromeAction::Config => {
                                        agents_pending = true;
                                        server_out.extend(encode_frame(&ClientMessage::Agents));
                                    }
                                },
                                // A snapshot refreshes the open modal, or opens
                                // it if the user asked and is still waiting.
                                // Anything else is a late reply to a mutation on
                                // a modal already closed - dropped, so it cannot
                                // reopen what the user dismissed. Opening one
                                // modal closes the other: with a single modal at
                                // a time, keys and paint can never disagree
                                // about which one is on top.
                                ServerMessage::TaskStarted { error } => {
                                    if let Some(ti) = task.as_mut().filter(|ti| ti.pending) {
                                        ti.pending = false;
                                        if let Some(error) = error {
                                            ti.error = Some(error);
                                            write_stdout(&ti.overlay().render(cols, rows));
                                        } else {
                                            task = None;
                                            server_out
                                                .extend(encode_frame(&ClientMessage::Refresh));
                                        }
                                    }
                                }
                                ServerMessage::TaskDraft { task: draft } => {
                                    if taskman
                                        .as_ref()
                                        .is_none_or(|tv| tv.compose_pending != Some(draft.id))
                                    {
                                        continue;
                                    }
                                    if taskman.take().is_some() {
                                        server_out.extend(encode_frame(&ClientMessage::TasksClose));
                                    }
                                    task = Some(TaskInput::from_task(*draft));
                                    server_out.extend(encode_frame(&ClientMessage::Suggest));
                                    if let Some(ti) = &task {
                                        write_stdout(&ti.overlay().render(cols, rows));
                                    }
                                }
                                ServerMessage::Tasks {
                                    items,
                                    total,
                                    query,
                                    revision,
                                } => {
                                    if let Some(tv) = &mut taskman {
                                        tv.refresh_page(items, total, query, revision);
                                    } else if tasks_pending {
                                        agentman = None;
                                        taskman =
                                            Some(TaskView::paged(items, total, query, revision));
                                    }
                                    tasks_pending = false;
                                    if let Some(tv) = &mut taskman {
                                        for request in tv.requests() {
                                            server_out.extend(encode_frame(&request));
                                        }
                                        write_stdout(&tv.render(cols, rows));
                                    }
                                }
                                ServerMessage::TaskDetailError { id, error } => {
                                    if let Some(tv) = &mut taskman {
                                        tv.detail_error(id, error);
                                        write_stdout(&tv.render(cols, rows));
                                    }
                                }
                                ServerMessage::TaskDetail { chunk } => {
                                    if let Some(tv) = &mut taskman {
                                        if let Some(draft) = tv.receive_detail(&chunk) {
                                            task = Some(TaskInput::from_task(draft));
                                            taskman = None;
                                            server_out
                                                .extend(encode_frame(&ClientMessage::TasksClose));
                                            server_out
                                                .extend(encode_frame(&ClientMessage::Suggest));
                                            if let Some(ti) = &task {
                                                write_stdout(&ti.overlay().render(cols, rows));
                                            }
                                        } else {
                                            if let Some(request) = tv.detail_continuation(&chunk) {
                                                server_out.extend(encode_frame(&request));
                                            }
                                            for request in tv.requests() {
                                                server_out.extend(encode_frame(&request));
                                            }
                                            write_stdout(&tv.render(cols, rows));
                                        }
                                    }
                                }
                                ServerMessage::AgentConfigFiles { items } => {
                                    if let Some(view) = &mut agentman {
                                        view.refresh_files(items);
                                        write_stdout(&view.render(cols, rows));
                                    }
                                }
                                ServerMessage::AgentConfigOpened { error } => {
                                    if let Some(error) = error {
                                        if let Some(view) = &mut agentman {
                                            view.file_error(error);
                                            write_stdout(&view.render(cols, rows));
                                        }
                                    } else {
                                        agentman = None;
                                        server_out.extend(encode_frame(&ClientMessage::Refresh));
                                    }
                                }
                                ServerMessage::AutoApproval { enabled, error } => {
                                    if let Some(view) = &mut agentman {
                                        view.auto_approval(enabled);
                                        view.connector_error(error.clone());
                                        write_stdout(&view.render(cols, rows));
                                    }
                                    if let Some(view) = &mut settings {
                                        view.auto_approval(enabled, error);
                                        write_stdout(&view.render(cols, rows));
                                    }
                                }
                                ServerMessage::Agents {
                                    items,
                                    error,
                                    auto_approve,
                                    auto_update_connectors,
                                    auto_install_connectors,
                                } => {
                                    if let Some(view) = &mut settings {
                                        view.refresh_agents(items, auto_approve, error);
                                        write_stdout(&view.render(cols, rows));
                                    } else {
                                        if let Some(av) = &mut agentman {
                                            av.refresh(items);
                                        } else if agents_pending {
                                            if taskman.take().is_some() {
                                                server_out.extend(encode_frame(
                                                    &ClientMessage::TasksClose,
                                                ));
                                            }
                                            agentman = Some(AgentsView::new(items));
                                        }
                                        if let Some(av) = &mut agentman {
                                            av.auto_approval(auto_approve);
                                            av.auto_update_connectors(auto_update_connectors);
                                            av.auto_install_connectors(auto_install_connectors);
                                            av.connector_error(error);
                                            write_stdout(&av.render(cols, rows));
                                        }
                                    }
                                    agents_pending = false;
                                }
                                ServerMessage::ThemeChanged { theme } => {
                                    if overlay::ui_theme() != theme {
                                        overlay::set_ui_theme(theme);
                                        theme_changed = true;
                                    }
                                    if let Some(view) = &mut settings {
                                        view.refresh_theme(theme);
                                    }
                                }
                                ServerMessage::Settings {
                                    settings: snapshot,
                                    saved,
                                    error,
                                } => {
                                    confirm_close = snapshot.confirm_close;
                                    confirm_tab_close = snapshot.confirm_tab_close;
                                    combined.settings(
                                        &mut combined_link,
                                        &origin,
                                        snapshot.combined_projects,
                                    );
                                    can_clone = Some(snapshot.can_clone_project);
                                    if let Some(view) = &mut clone_parked {
                                        view.set_clone_support(snapshot.can_clone_project);
                                    }
                                    if let Some(view) = &mut new_project {
                                        view.hint_clone_support(can_clone);
                                        if view.is_clone() {
                                            view.set_clone_support(snapshot.can_clone_project);
                                            write_stdout(&view.overlay().render(cols, rows));
                                        }
                                    }
                                    if tab_move.capability(
                                        snapshot.can_move_tabs_between_projects,
                                        &mut menu,
                                        &mut server_out,
                                    ) {
                                        menu_opened = true;
                                    }
                                    last_hover = None;
                                    write_stdout(tty::mouse_motion_mode(true));
                                    if overlay::ui_theme() != snapshot.effective_theme {
                                        overlay::set_ui_theme(snapshot.effective_theme);
                                        theme_changed = true;
                                    }
                                    status_top = snapshot.status_top;
                                    if let Some(view) = &mut agentman {
                                        view.auto_install_connectors(
                                            snapshot.auto_install_connectors,
                                        );
                                        view.auto_update_connectors(
                                            snapshot.auto_update_connectors,
                                        );
                                        view.connector_error(error.clone());
                                        write_stdout(&view.render(cols, rows));
                                    }
                                    if let Some(view) = &mut settings {
                                        view.refresh(*snapshot, saved, error);
                                    } else if settings_pending {
                                        if taskman.take().is_some() {
                                            server_out
                                                .extend(encode_frame(&ClientMessage::TasksClose));
                                        }
                                        agentman = None;
                                        settings = Some(SettingsView::new(*snapshot, saved, error));
                                        server_out.extend(encode_frame(&ClientMessage::Agents));
                                    }
                                    settings_pending = false;
                                    if let Some(view) = &settings {
                                        write_stdout(&view.render(cols, rows));
                                    }
                                }
                                ServerMessage::Workspaces { current, entries } => {
                                    if sessions_pending {
                                        let state = SessionsState::from_remote(entries, &current);
                                        write_stdout(&state.overlay().render(cols, rows));
                                        sessions = Some(state);
                                    }
                                    sessions_pending = false;
                                }
                                ServerMessage::ProjectDirectoryChanged { project, error } => {
                                    if new_project
                                        .as_ref()
                                        .and_then(NewProjectView::directory_project)
                                        == Some(project)
                                    {
                                        if let Some(error) = error {
                                            if let Some(view) = &mut new_project {
                                                view.reject(error);
                                                write_stdout(&view.overlay().render(cols, rows));
                                            }
                                        } else {
                                            new_project = None;
                                            server_out
                                                .extend(encode_frame(&ClientMessage::Refresh));
                                        }
                                    }
                                }
                                receipt @ (ServerMessage::ProjectCreated { .. }
                                | ServerMessage::ProjectCloned { .. }) => {
                                    // Two receipts, each settling only the
                                    // request it answers.
                                    let outcome = match receipt {
                                        ServerMessage::ProjectCloned { error } => {
                                            actions::finish_project_clone(
                                                error,
                                                &mut new_project,
                                                &mut clone_parked,
                                            )
                                        }
                                        ServerMessage::ProjectCreated { error }
                                            if std::mem::take(&mut project_create_pending) =>
                                        {
                                            actions::finish_project_create(error, &mut new_project)
                                        }
                                        _ => actions::CreateReceipt::Hidden,
                                    };
                                    match outcome {
                                        actions::CreateReceipt::Hidden => {}
                                        actions::CreateReceipt::Rejected => {
                                            if let Some(view) = &new_project {
                                                write_stdout(&view.overlay().render(cols, rows));
                                            }
                                        }
                                        // The server has switched to the new
                                        // Project's fresh Tab. Drop a Manage
                                        // Projects modal this was opened from,
                                        // so the user lands in it.
                                        actions::CreateReceipt::Opened => {
                                            projectman = None;
                                            projects_pending = false;
                                            server_out
                                                .extend(encode_frame(&ClientMessage::Refresh));
                                        }
                                    }
                                }
                                // Project managers and Quick actions request
                                // Workspace projections only when opened.
                                ServerMessage::Workspace {
                                    name,
                                    active_project,
                                    projects,
                                } => {
                                    combined_link.host(&name);
                                    match combined.arrive(&origin, &name, active_project, &projects)
                                    {
                                        combined::Arrival::None => {}
                                        combined::Arrival::Focus(project) => server_out.extend(
                                            encode_frame(&ClientMessage::ProjectSwitch { project }),
                                        ),
                                        combined::Arrival::Stale(reason) => {
                                            menu = None;
                                            machines = Some(machines::MachinesView::open(
                                                machine_waker.clone(),
                                                options,
                                                remote.then_some(name.as_str()),
                                                Some(&reason),
                                            ));
                                            frame.extend_from_slice(
                                                &machines.as_ref().unwrap().render(cols, rows),
                                            );
                                        }
                                    }
                                    if let Some(project) = directory_project_pending.take() {
                                        if let Some(owner) =
                                            projects.iter().find(|owner| owner.id == project)
                                        {
                                            let picker = NewProjectView::change_directory(
                                                project,
                                                owner.root.clone(),
                                                remote,
                                            );
                                            write_stdout(&picker.overlay().render(cols, rows));
                                            // A clone still owed its receipt
                                            // steps aside; it is never dropped.
                                            if new_project
                                                .as_ref()
                                                .is_some_and(NewProjectView::is_cloning)
                                            {
                                                clone_parked = new_project.take();
                                            }
                                            new_project = Some(picker);
                                        }
                                    }
                                    if let Some(ms) = &mut menu {
                                        if let Some(palette) = &mut ms.palette {
                                            // The session cache only: listing
                                            // other hosts asks no server.
                                            let offers = if combined.enabled() {
                                                let profiles = machines::catalog_path()
                                                    .and_then(|path| machines::list_at(&path))
                                                    .unwrap_or_default();
                                                combined.offers(&combined_link, &origin, &profiles)
                                            } else {
                                                Vec::new()
                                            };
                                            palette.refresh_projects(
                                                &projects,
                                                &offers,
                                                &mut ms.sel,
                                            );
                                            server_out
                                                .extend(encode_frame(&ClientMessage::Refresh));
                                        }
                                    }
                                    if let Some(view) = &mut projectman {
                                        view.refresh(name, projects);
                                    } else if projects_pending {
                                        projectman = Some(ProjectsView::new(name, projects));
                                    }
                                    projects_pending = false;
                                    if let Some(view) = &projectman {
                                        write_stdout(&view.overlay().render(cols, rows));
                                    }
                                }
                                ServerMessage::Switcher {
                                    open,
                                    enabled,
                                    entries,
                                } => {
                                    if open {
                                        menu = Some(MenuState::custom(
                                            "Find Tabs and Agents".into(),
                                            Vec::new(),
                                        ));
                                    }
                                    if let Some(state) =
                                        menu.as_mut().filter(|state| open || state.is_switcher())
                                    {
                                        if let Some(palette) = &mut state.palette {
                                            palette.refresh_switcher(
                                                &entries,
                                                enabled,
                                                &mut state.sel,
                                            );
                                            server_out
                                                .extend(encode_frame(&ClientMessage::Refresh));
                                        }
                                    }
                                }
                                ServerMessage::OverwatchModels { request, catalog } => {
                                    if overwatch_picker.receive(
                                        request,
                                        catalog,
                                        &overwatch_state,
                                        &mut menu,
                                    ) {
                                        server_out.extend(encode_frame(&ClientMessage::Refresh));
                                    }
                                }
                                ServerMessage::Overwatch {
                                    state,
                                    providers,
                                    open,
                                } => {
                                    if overwatch_picker.state_changed(
                                        &state,
                                        &mut menu,
                                        &mut rename,
                                    ) {
                                        server_out.extend(encode_frame(&ClientMessage::Refresh));
                                    }
                                    overwatch_state = state.clone();
                                    if let Some(view) = &mut settings {
                                        if view.refresh_overwatch(&state) {
                                            write_stdout(&view.render(cols, rows));
                                        }
                                    }
                                    if crate::overwatch::update(&mut menu, &state, &providers, open)
                                    {
                                        server_out.extend(encode_frame(&ClientMessage::Refresh));
                                    }
                                }
                                ServerMessage::AgentExplanation { .. } => {}
                                ServerMessage::Panes { .. }
                                | ServerMessage::PaneFocused { .. }
                                | ServerMessage::HierarchyFocused { .. }
                                | ServerMessage::TabMoved { .. }
                                | ServerMessage::PaneOutput { .. }
                                | ServerMessage::PaneSent { .. }
                                | ServerMessage::PaneOutputWaited { .. }
                                | ServerMessage::AgentWaited { .. }
                                | ServerMessage::PaneAttached { .. }
                                | ServerMessage::PaneAttachRejected { .. }
                                | ServerMessage::PaneAttachRevoked { .. }
                                | ServerMessage::Instructions { .. }
                                | ServerMessage::InstructionChanged { .. } => {}
                                ServerMessage::AgentLaunchResult { .. } => {}
                                ServerMessage::WorkspaceImported { .. }
                                | ServerMessage::Worktrees(_)
                                | ServerMessage::Runs { .. }
                                | ServerMessage::Artifacts { .. }
                                | ServerMessage::RunForked(_) => {}
                                // Delegation replies serve one-shot requests;
                                // the attach stream never receives them.
                                ServerMessage::Delegation { .. }
                                | ServerMessage::DelegationExplained { .. }
                                | ServerMessage::ServerUpgradeResult(_) => {}
                                // Only this attachment's own rail produces the
                                // request, and it is checked against the saved
                                // catalog again before any connection starts.
                                ServerMessage::CombinedProjectSelect { source, project } => {
                                    // An unsolicited or stale request does no
                                    // work: no catalog read and no connection.
                                    if !combined.solicited(
                                        &mut combined_link,
                                        &source,
                                        project,
                                        std::time::Instant::now(),
                                    ) {
                                        continue;
                                    }
                                    let profiles = machines::catalog_path()
                                        .and_then(|path| machines::list_at(&path))
                                        .unwrap_or_default();
                                    match combined.select(&origin, source, project, &profiles) {
                                        Ok(combined::Choice::Machine(profile)) => {
                                            outcome = Outcome::Machine(profile);
                                        }
                                        Ok(combined::Choice::Local) => {
                                            outcome = Outcome::LocalMachine;
                                        }
                                        Err(reason) => {
                                            combined_link.touch();
                                            menu = None;
                                            machines = Some(machines::MachinesView::open(
                                                machine_waker.clone(),
                                                options,
                                                remote_name.as_deref(),
                                                Some(&reason),
                                            ));
                                            frame.extend_from_slice(
                                                &machines.as_ref().unwrap().render(cols, rows),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        // Keep the overlay on top of any pane repaint
                        // underneath - composited into the same atomic frame.
                        if !frame.is_empty() || theme_changed || menu_opened {
                            if let Some(v) = &machines {
                                frame.extend_from_slice(&v.render(cols, rows));
                            } else if let Some(v) = &view {
                                frame.extend_from_slice(&v.render(cols, rows));
                            } else if let Some(ti) = &task {
                                frame.extend_from_slice(&ti.overlay().render(cols, rows));
                            } else if let Some((overlay, _)) = &close_confirm {
                                frame.extend_from_slice(&overlay.render(cols, rows));
                            } else if let Some((ri, _)) = &rename {
                                frame.extend_from_slice(&ri.overlay().render(cols, rows));
                            } else if let Some(st) = &sessions {
                                frame.extend_from_slice(&st.overlay().render(cols, rows));
                            } else if let Some(tv) = &taskman {
                                frame.extend_from_slice(&tv.render(cols, rows));
                            } else if let Some(av) = &agentman {
                                frame.extend_from_slice(&av.render(cols, rows));
                            } else if let Some(settings) = &settings {
                                frame.extend_from_slice(&settings.render(cols, rows));
                            } else if let Some(about) = &about {
                                frame.extend_from_slice(&about.render(cols, rows));
                            } else if let Some(view) = &new_project {
                                frame.extend_from_slice(&view.overlay().render(cols, rows));
                            } else if let Some(projects) = &projectman {
                                frame.extend_from_slice(&projects.overlay().render(cols, rows));
                            } else if let Some(ms) = menu.as_ref() {
                                frame.extend_from_slice(&menu::render_menu(
                                    ms, cols, rows, status_top, prefix,
                                ));
                            }
                            if !frame.is_empty() {
                                write_sync_frame(&frame);
                            }
                        }
                        if let Some(error) = disconnect {
                            return Err(error);
                        }
                    }
                    if ev.is_writable() || !server_out.is_empty() {
                        service_server_output(
                            poll.registry(),
                            &mut stream,
                            &mut server_out,
                            &mut server_write_interest,
                        )?;
                    }
                }
                _ => {}
            }
        }
        if let Some(clicked) = tab_move_ask.take() {
            // Shown at once and cancellable; its offer arrives numbered, and
            // only from a host that advertised this generation.
            let pending = tab_move.ask(clicked, &mut server_out);
            write_stdout(&menu::render_menu(&pending, cols, rows, status_top, prefix));
            menu = Some(pending);
            service_server_output(
                poll.registry(),
                &mut stream,
                &mut server_out,
                &mut server_write_interest,
            )?;
        }
        if let Some((source, project)) = combined_pick.take() {
            let profiles = machines::catalog_path()
                .and_then(|path| machines::list_at(&path))
                .unwrap_or_default();
            match combined.choose(&combined_link, &origin, source, project, &profiles) {
                Ok(combined::Choice::Machine(profile)) => outcome = Outcome::Machine(profile),
                Ok(combined::Choice::Local) => outcome = Outcome::LocalMachine,
                Err(reason) => {
                    combined_link.touch();
                    menu = None;
                    machines = Some(machines::MachinesView::open(
                        machine_waker.clone(),
                        options,
                        remote_name.as_deref(),
                        Some(&reason),
                    ));
                    server_out.extend(encode_frame(&ClientMessage::Refresh));
                    service_server_output(
                        poll.registry(),
                        &mut stream,
                        &mut server_out,
                        &mut server_write_interest,
                    )?;
                }
            }
        }
        let candidate = match &outcome {
            Outcome::Machine(profile) => {
                Some((profile.target.as_str(), profile.workspace.as_str()))
            }
            Outcome::RemoteWorkspace(name) => options
                .remote_target
                .as_deref()
                .map(|target| (target, name.as_str())),
            _ => None,
        };
        if let Some((target, workspace)) = candidate {
            if let Err(error) = prepare(
                WorkspacePreparation::ConnectRemote(target),
                workspace,
                winch_fd,
            ) {
                if (cols, rows) != tty_size(libc::STDOUT_FILENO) {
                    tty::wake_winch();
                }
                combined.clear_pending();
                outcome = Outcome::Exit;
                sessions = None;
                if let Some(view) = &mut machines {
                    view.set_error(error.to_string());
                } else {
                    machines = Some(machines::MachinesView::open(
                        machine_waker.clone(),
                        options,
                        remote_name.as_deref(),
                        Some(&error.to_string()),
                    ));
                }
                server_out.extend(encode_frame(&ClientMessage::Refresh));
                service_server_output(
                    poll.registry(),
                    &mut stream,
                    &mut server_out,
                    &mut server_write_interest,
                )?;
            }
        }
        if let Some(name) = create_workspace.take() {
            let requested = if remote {
                options
                    .remote_target
                    .as_deref()
                    .map(WorkspacePreparation::CreateRemote)
            } else {
                Some(WorkspacePreparation::CreateLocal)
            };
            let result = requested
                .ok_or_else(|| std::io::Error::other("Missing remote host"))
                .and_then(|action| prepare(action, &name, winch_fd));
            match result {
                Ok(_) if remote => outcome = Outcome::RemoteWorkspace(name),
                Ok(bound) => outcome = Outcome::Switch(created_socket(&sock_path, &name, bound)),
                Err(error) => {
                    if let Some((input, RenameTarget::NewWorkspace)) = &mut rename {
                        input.error = Some(error.to_string().chars().take(256).collect());
                        // Refresh the original attachment after any interactive SSH prompt.
                        server_out.extend(encode_frame(&ClientMessage::Refresh));
                        service_server_output(
                            poll.registry(),
                            &mut stream,
                            &mut server_out,
                            &mut server_write_interest,
                        )?;
                        write_sync_frame(&input.overlay().render(cols, rows));
                    }
                }
            }
        }
        if !matches!(outcome, Outcome::Exit) {
            combined_left = true;
            leave_snapshot(
                combined,
                &origin,
                &outcome,
                &mut stream,
                &mut decoder,
                &mut server_out,
            );
            server_out.extend(encode_frame(&ClientMessage::Detach));
            let _ = flush(&mut stream, &mut server_out);
            break 'outer;
        }
        if let Some((cols, rows)) = resizes.take_due(std::time::Instant::now()) {
            server_out.extend(encode_frame(&ClientMessage::Resize { cols, rows }));
            service_server_output(
                poll.registry(),
                &mut stream,
                &mut server_out,
                &mut server_write_interest,
            )?;
        }
        if let Some(view) = &mut about {
            let now = std::time::Instant::now();
            if view.tick(now, cols, rows) {
                write_sync_frame(&view.render(cols, rows));
            }
        }
        let switcher_open = menu.as_ref().is_some_and(MenuState::is_switcher);
        if switcher_open != switcher_subscribed {
            switcher_subscribed = switcher_open;
            server_out.extend(encode_frame(&ClientMessage::SwitcherSubscribe {
                on: switcher_open,
            }));
            service_server_output(
                poll.registry(),
                &mut stream,
                &mut server_out,
                &mut server_write_interest,
            )?;
        }
        if let Some(view) = &mut machines {
            let completed = view.complete();
            if let Some(discovery) = view.take_discovery() {
                combined.discovered(discovery);
            }
            if view.take_profiles_changed() {
                combined_link.touch();
            }
            if completed {
                view.repaint(cols, rows, &mut server_out);
                if !server_out.is_empty() {
                    service_server_output(
                        poll.registry(),
                        &mut stream,
                        &mut server_out,
                        &mut server_write_interest,
                    )?;
                }
            }
        }
        // Closing Servers may follow an edit made in the same key batch.
        if machines_open && machines.is_none() {
            combined_link.touch();
        }
        machines_open = machines.is_some();
        // Reached on every wakeup, but RenderOps, keys and resizes change
        // neither counter: only a new aggregate reads the catalog or projects.
        if combined.needs_sync(&combined_link) {
            let profiles = if combined.enabled() {
                machines::catalog_path()
                    .and_then(|path| machines::list_at(&path))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            combined.sync(&mut combined_link, &origin, &profiles, &mut server_out);
            if !server_out.is_empty() {
                service_server_output(
                    poll.registry(),
                    &mut stream,
                    &mut server_out,
                    &mut server_write_interest,
                )?;
            }
        }
        // Tell the server when an overlay starts/stops covering the frame:
        // our overlay writes desync its per-client render caches, so damage
        // batches must re-emit absolute positions/styles while one is up.
        let now_open = view.is_some()
            || task.is_some()
            || close_confirm.is_some()
            || rename.is_some()
            || sessions.is_some()
            || machines.is_some()
            || taskman.is_some()
            || agentman.is_some()
            || settings.is_some()
            || about.is_some()
            || new_project.is_some()
            || projectman.is_some()
            || menu.is_some();
        if now_open != overlay_visible {
            overlay_visible = now_open;
            server_out.extend(encode_frame(&ClientMessage::OverlayVisible {
                on: now_open,
            }));
            service_server_output(
                poll.registry(),
                &mut stream,
                &mut server_out,
                &mut server_write_interest,
            )?;
        }
    }

    if !combined_left {
        leave_snapshot(
            combined,
            &origin,
            &outcome,
            &mut stream,
            &mut decoder,
            &mut server_out,
        );
    }
    // Terminal teardown (leave alt screen, restore termios) happens in the
    // caller's TtyGuard Drop; a Switch outcome keeps the terminal as-is and
    // reconnects.
    Ok((outcome, sock_path, remote_name))
}

/// Before leaving a host for another one, take its final Project list so the
/// next rail shows what was there when the user left rather than what was there
/// when they arrived. One bounded request on the connection that is closing;
/// a slow or legacy peer simply keeps the earlier snapshot.
fn leave_snapshot(
    combined: &mut combined::Registry,
    origin: &combined::Origin,
    outcome: &Outcome,
    stream: &mut UnixStream,
    decoder: &mut FrameDecoder,
    server_out: &mut Vec<u8>,
) {
    if !combined.enabled() || !matches!(outcome, Outcome::Machine(_) | Outcome::LocalMachine) {
        return;
    }
    server_out.extend(encode_frame(&ClientMessage::WorkspaceState));
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(400);
    let fd = stream.as_raw_fd();
    let mut buf = [0u8; 16 * 1024];
    loop {
        if flush(stream, server_out).is_err() {
            return;
        }
        let mut messages = Vec::new();
        if drain_server_messages(decoder, &mut messages).is_err() {
            return;
        }
        for message in messages {
            if let ServerMessage::Workspace { name, projects, .. } = message {
                combined.store(origin, &name, &projects);
                return;
            }
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return;
        }
        let events = libc::POLLIN
            | if server_out.is_empty() {
                0
            } else {
                libc::POLLOUT
            };
        let mut wait = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        // SAFETY: `wait` is one live pollfd for the socket this function borrows.
        if unsafe { libc::poll(&mut wait, 1, left.as_millis() as libc::c_int) } <= 0 {
            return;
        }
        match stream.read(&mut buf) {
            Ok(0) => return,
            Ok(read) => decoder.push(&buf[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) => {}
            Err(_) => return,
        }
    }
}

fn server_disconnect_error(context: &str, source: Option<std::io::Error>) -> std::io::Error {
    match source {
        Some(error) => std::io::Error::new(
            error.kind(),
            format!("{context} failed before a detach or exit response: {error}"),
        ),
        None => std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            format!("{context} closed before a detach or exit response"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unexpected_server_eof_is_not_a_clean_attach_exit() {
        let error = server_disconnect_error("server connection", None);
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
        assert!(error
            .to_string()
            .contains("before a detach or exit response"));
    }

    #[test]
    fn attach_refuses_only_the_workspace_that_owns_this_pane() {
        let own = Path::new("/run/user/1000/uniterm/main.sock");
        let error = refuse_own_workspace(own, Some(own.as_os_str())).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error
            .to_string()
            .contains("already inside Workspace 'main'"));
        let other = Path::new("/run/user/1000/uniterm/work.sock");
        assert!(refuse_own_workspace(other, Some(own.as_os_str())).is_ok());
        assert!(refuse_own_workspace(own, None).is_ok());
    }

    #[test]
    fn server_read_failure_keeps_its_error_kind_and_context() {
        let error = server_disconnect_error(
            "server connection",
            Some(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "peer vanished",
            )),
        );
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
        assert!(error.to_string().contains("peer vanished"));
    }
}
