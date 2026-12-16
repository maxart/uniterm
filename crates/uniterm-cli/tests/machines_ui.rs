//! Exercise Servers creation, editing, Local return and idle behavior through a real PTY.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use uniterm_proto::{encode_frame, ClientMessage, FrameDecoder, ServerMessage};
use uniterm_server::Terminal;

mod common;

const TIMEOUT: Duration = Duration::from_secs(5);
const BACKGROUND: &str = "servers fixture background";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct DirectoryGuard(PathBuf);

impl Drop for DirectoryGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    child: ChildGuard,
    master: File,
    // Keep a slave open so macOS preserves unread output after child exit.
    _slave: File,
    stream: UnixStream,
    decoder: FrameDecoder,
    messages: VecDeque<ClientMessage>,
    screen: Terminal,
}

impl Fixture {
    fn start() -> (Self, DirectoryGuard) {
        common::isolate_state();
        let workspace = common::unique_workspace_name();
        let runtime = common::socket_root().join(format!("mu-{}", common::unique_nonce()));
        let directory = DirectoryGuard(runtime.clone());
        std::fs::create_dir_all(runtime.join("uniterm")).unwrap();
        let state = runtime.join("state");
        let listener =
            UnixListener::bind(runtime.join("uniterm").join(format!("{workspace}.sock"))).unwrap();
        // A regression must be observable without opening a real SSH connection.
        let ssh = runtime.join("ssh");
        std::fs::write(
            &ssh,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$XDG_RUNTIME_DIR/ssh-called\"\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(runtime.clone()).chain(std::env::split_paths(&path)),
        )
        .unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut master = 0;
        let mut slave = 0;
        let mut size = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: all output pointers and the initial window size are live.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &raw mut size,
                )
            },
            0
        );
        // SAFETY: each new descriptor is transferred to exactly one owner.
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        // SAFETY: fcntl only updates flags on the owned master descriptor.
        unsafe {
            let flags = libc::fcntl(master.as_raw_fd(), libc::F_GETFL);
            assert!(flags >= 0);
            assert_eq!(
                libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK),
                0
            );
        }
        let mut child = ChildGuard(
            ProcessCommand::new(
                std::env::var_os("UNITERM_TEST_ATTACH_BINARY")
                    .unwrap_or_else(|| env!("CARGO_BIN_EXE_ut").into()),
            )
            .args(["attach", &workspace])
            .env("XDG_STATE_HOME", &state)
            .env("PATH", path)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("XDG_CONFIG_HOME", &runtime)
            .env("TERM", "xterm-256color")
            .env_remove("UNITERM_SOCKET")
            .env_remove("UNITERM_PANE_ID")
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()))
            .spawn()
            .unwrap(),
        );
        let deadline = Instant::now() + TIMEOUT;
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("accept: {error}"),
            }
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "attach exited before connecting"
            );
            assert!(Instant::now() < deadline, "attach never connected");
            thread::sleep(Duration::from_millis(5));
        };
        stream.set_nonblocking(true).unwrap();
        let mut fixture = Self {
            child,
            master,
            _slave: slave,
            stream,
            decoder: FrameDecoder::new(),
            messages: VecDeque::new(),
            screen: Terminal::new(80, 24),
        };
        fixture.wait_screen(BACKGROUND);
        (fixture, directory)
    }

    // Serve only deterministic frames, never spawn a shell or a real Workspace.
    // Refresh must repaint the background so the client exercises recomposition.
    fn pump(&mut self) -> usize {
        assert!(
            self.child.0.try_wait().unwrap().is_none(),
            "attach unexpectedly exited"
        );
        let mut buffer = [0; 8192];
        loop {
            match self.stream.read(&mut buffer) {
                Ok(0) => panic!("attach disconnected"),
                Ok(n) => self.decoder.push(&buffer[..n]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => panic!("socket read: {error}"),
            }
        }
        while let Some(message) = self.decoder.decode::<ClientMessage>().unwrap() {
            match message {
                ClientMessage::Attach { cols, rows, .. } => {
                    assert_eq!((cols, rows), (80, 24));
                    self.render();
                }
                ClientMessage::Refresh | ClientMessage::Resize { .. } => self.render(),
                ClientMessage::WorkspaceState => {
                    self.stream
                        .write_all(&encode_frame(&ServerMessage::Workspace {
                            name: "fixture".into(),
                            active_project: uniterm_core::ProjectId(1),
                            projects: Vec::new(),
                        }))
                        .unwrap();
                }
                // Visibility bookkeeping is not an action or Pane input.
                ClientMessage::OverlayVisible { .. } => {}
                other => self.messages.push_back(other),
            }
        }
        let mut bytes = 0;
        loop {
            match self.master.read(&mut buffer) {
                Ok(0) => panic!("PTY closed"),
                Ok(n) => {
                    self.screen.feed(&buffer[..n]);
                    bytes += n;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => panic!("PTY read: {error}"),
            }
        }
        bytes
    }

    fn render(&mut self) {
        self.stream
            .write_all(&encode_frame(&ServerMessage::RenderOps(
                format!("\x1b[0m\x1b[2J\x1b[H{BACKGROUND}").into_bytes(),
            )))
            .unwrap();
    }

    fn send(&mut self, bytes: &[u8]) {
        // One write deliberately covers prefix and shortcut in the same chunk.
        assert_eq!(self.master.write(bytes).unwrap(), bytes.len());
    }

    fn click_text(&mut self, text: &str) {
        self.wait_screen(text);
        let grid = self.screen.grid();
        // All controls located by the fixture have one ASCII cell per glyph.
        assert!(text.is_ascii());
        for y in 0..grid.height() {
            for x in 0..=grid.width().saturating_sub(text.len() as u16) {
                if text
                    .chars()
                    .enumerate()
                    .all(|(offset, ch)| grid.get(x + offset as u16, y).ch == ch)
                {
                    let (col, row) = (x + 1, y + 1);
                    self.send(format!("\x1b[<0;{col};{row}M\x1b[<0;{col};{row}m").as_bytes());
                    return;
                }
            }
        }
        panic!("missing control {text}");
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let size = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        self.screen.resize(cols, rows);
        // SAFETY: this master descriptor and child belong to the fixture.
        unsafe {
            assert_eq!(
                libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size),
                0
            );
            assert_eq!(
                libc::kill(self.child.0.id() as libc::pid_t, libc::SIGWINCH),
                0
            );
        }
    }

    fn wait_screen(&mut self, text: &str) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            self.pump();
            if self.screen.dump_text().contains(text) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "missing {text:?}: {}",
                self.screen.dump_text()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn drain(&mut self) {
        let deadline = Instant::now() + TIMEOUT;
        let mut quiet_since = Instant::now();
        loop {
            if self.pump() > 0 {
                quiet_since = Instant::now();
            }
            if quiet_since.elapsed() >= Duration::from_millis(100) {
                return;
            }
            assert!(Instant::now() < deadline, "output never settled");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn assert_idle(&mut self) {
        self.drain();
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            assert_eq!(self.pump(), 0, "idle overlay emitted terminal bytes");
            assert!(
                self.messages.is_empty(),
                "unexpected messages: {:?}",
                self.messages
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn servers_native_pty_add_edit_disable_local_and_idle() {
    let (mut fixture, directory) = Fixture::start();
    fixture
        .stream
        .write_all(&encode_frame(&ServerMessage::MachineNavigation {
            local: false,
        }))
        .unwrap();
    fixture.wait_screen("No saved Servers");
    fixture.assert_idle();
    fixture.click_text("a Add");
    fixture.wait_screen("Add Server");
    fixture.assert_idle();
    let wide = fixture.screen.dump_text();
    assert!(
        wide.contains("Server label") && wide.contains("SSH target") && wide.contains("Workspace")
    );
    assert!(!wide.contains("No saved Servers"), "{wide}");
    fixture.click_text("Enter Save");
    fixture.wait_screen("Enter a server label.");
    fixture.send(&[0xc3]);
    fixture.drain();
    fixture.send(&[0xa9]);
    fixture.wait_screen("é█");
    fixture.send(b"\x15Build\r");
    fixture.wait_screen("Enter an SSH target.");
    fixture.resize(36, 13);
    fixture.wait_screen("SSH target  ");
    fixture.assert_idle();
    let narrow = fixture.screen.dump_text();
    assert!(
        narrow.contains("Server label  Build") && narrow.contains("Workspace  default"),
        "{narrow}"
    );
    fixture.send(b"build\twork");
    fixture.wait_screen("work█");
    fixture.click_text("SSH target");
    fixture.wait_screen("build█");
    fixture.resize(80, 24);
    fixture.wait_screen("Enter a hostname, user@host, or an SSH config alias.");
    fixture.drain();
    fixture.click_text("Icon");
    fixture.wait_screen("One symbol or emoji.");
    fixture.send("★".as_bytes());
    fixture.wait_screen("★█");
    fixture.send(b"\t#62A0EA");
    fixture.wait_screen("#62A0EA█");
    fixture.drain();
    fixture.click_text("Enter Save");
    fixture.wait_screen("Build  build / work");
    fixture.assert_idle();
    fixture.send(b"aBuild\tother\r");
    fixture.wait_screen("A server already uses this label.");
    fixture.wait_screen("Build█");
    fixture.click_text("Esc Cancel");
    fixture.wait_screen("Build  build / work");
    fixture.send(b"e");
    fixture.wait_screen("disabled");
    fixture.click_text("n Edit");
    fixture.wait_screen("Edit Server");
    fixture.send(b"\x15Discarded");
    fixture.wait_screen("Discarded█");
    fixture.click_text("Esc Cancel");
    fixture.wait_screen("Build  build / work");
    fixture.drain();
    assert!(!fixture.screen.dump_text().contains("Discarded"));
    fixture.send(b"n\x15Renamed\r");
    fixture.wait_screen("Renamed  build / work");
    fixture.assert_idle();
    let profiles =
        uniterm_client::machines::list_at(&directory.0.join("state/uniterm/machines.jsonl"))
            .unwrap();
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].label, "Renamed");
    assert_eq!(profiles[0].icon.as_deref(), Some("★"));
    assert_eq!(profiles[0].color.as_deref(), Some("#62a0ea"));
    assert!(
        !profiles[0].enabled,
        "editing must preserve the explicit disabled state"
    );
    fixture.send(b"l");
    fixture.wait_screen(BACKGROUND);
    fixture.assert_idle();
    assert!(!fixture.screen.dump_text().contains("Renamed"));
    fixture
        .stream
        .write_all(&encode_frame(&ServerMessage::MachineNavigation {
            local: false,
        }))
        .unwrap();
    fixture.wait_screen("Renamed");
    fixture.send(b"dy");
    fixture.wait_screen("No saved Servers");
    fixture.assert_idle();
}

#[test]
fn refresh_and_connect_detect_a_changed_or_removed_profile_before_starting_ssh() {
    use uniterm_client::machines::update_at;
    use uniterm_core::machine::{MachineEvent, MachineProfile};

    let (mut fixture, directory) = Fixture::start();
    let path = directory.0.join("state/uniterm/machines.jsonl");
    for label in ["Alpha", "Beta", "Gamma"] {
        update_at(&path, |_, id| {
            Ok(MachineEvent::Saved(MachineProfile {
                id,
                label: label.into(),
                target: label.to_lowercase(),
                workspace: "default".into(),
                enabled: true,
                icon: None,
                color: None,
            }))
        })
        .unwrap();
    }
    fixture
        .stream
        .write_all(&encode_frame(&ServerMessage::MachineNavigation {
            local: false,
        }))
        .unwrap();
    fixture.wait_screen("> Alpha");
    fixture.send(b"\x1b[B");
    fixture.wait_screen("> Beta");

    // Another writer moves Beta from row 1 to row 0 and changes its target.
    update_at(&path, |_, _| Ok(MachineEvent::Removed(1))).unwrap();
    update_at(&path, |profiles, _| {
        let mut beta = profiles.iter().find(|p| p.id == 2).unwrap().clone();
        beta.target = "moved".into();
        Ok(MachineEvent::Saved(beta))
    })
    .unwrap();
    fixture.send(b"r");
    fixture.wait_screen("> Beta  moved");
    fixture.wait_screen("selected server changed");
    fixture.assert_idle();
    assert!(!directory.0.join("ssh-called").exists());

    // The next row takes Beta's place after a second writer forgets it.
    // The first Enter only refreshes the selection for the user to review.
    update_at(&path, |_, _| Ok(MachineEvent::Removed(2))).unwrap();
    fixture.send(b"\r");
    fixture.wait_screen("> Gamma");
    fixture.wait_screen("selected server changed");
    fixture.assert_idle();
    assert!(!directory.0.join("ssh-called").exists());
}

#[test]
fn server_cards_match_project_half_rows_and_padding_hits() {
    use uniterm_client::machines::update_at;
    use uniterm_core::machine::{MachineEvent, MachineProfile};
    use uniterm_core::{Attrs, Color, Rect};

    let (mut fixture, directory) = Fixture::start();
    for label in ["東京", "Build"] {
        update_at(
            &directory.0.join("state/uniterm/machines.jsonl"),
            |_, id| {
                Ok(MachineEvent::Saved(MachineProfile {
                    id,
                    label: label.into(),
                    target: format!("host{id}"),
                    workspace: "dev".into(),
                    enabled: false,
                    icon: None,
                    color: None,
                }))
            },
        )
        .unwrap();
    }
    let rail = uniterm_proto::MachineRail {
        size: (80, 24),
        body: Rect::new(0, 1, 15, 22),
        cards: (0..5).map(|i| Rect::new(0, 4 + 3 * i, 15, 2)).collect(),
        local: Rect::new(0, 23, 8, 1),
        selector: "\x1b[22;1H + Add   Manage\x1b[24;1H Local   Serv… "
            .as_bytes()
            .to_vec(),
        buttons: vec![Rect::new(0, 21, 7, 1), Rect::new(8, 21, 7, 1)],
        enable_connect: Vec::new(),
    };
    fixture
        .stream
        .write_all(&encode_frame(&(
            ServerMessage::MachineNavigation { local: false },
            rail,
        )))
        .unwrap();
    fixture.wait_screen("SERVERS 2");
    let theme = uniterm_core::Theme::dark();
    let check_selection = |screen: &Terminal, y| {
        let grid = screen.grid();
        assert_eq!(grid.get(1, 2).ch, 'S');
        assert_eq!(grid.get(1, y).ch, '▸');
        for x in 0..15 {
            for (row, glyph) in [(y - 1, '▀'), (y + 2, '▄')] {
                let c = grid.get(x, row);
                assert_eq!(
                    (c.ch, c.fg, c.bg, c.attrs),
                    (glyph, theme.selection_bg, Color::Default, Attrs::REVERSE)
                );
            }
            assert_eq!(grid.get(x, y).bg, theme.selection_bg);
            assert_eq!(grid.get(x, y + 1).bg, theme.selection_bg);
        }
        assert_eq!(grid.get(15, y - 1).ch, ' ');
        assert_eq!(grid.get(1, 21).ch, '+');
    };
    check_selection(&fixture.screen, 4);
    assert_eq!(fixture.screen.grid().get(3, 4).ch, '東');
    fixture.send(b"\x1b[B");
    fixture.wait_screen("▸ Build");
    check_selection(&fixture.screen, 7);
    assert_eq!(fixture.screen.grid().get(0, 3).ch, ' ');
    fixture.assert_idle();
    // The last padding cell belongs to Build. A disabled card opens Manage.
    fixture.send(b"\x1b[<0;15;10M\x1b[<0;15;10m");
    fixture.wait_screen("> Build");
    assert!(!directory.0.join("ssh-called").exists());
}

#[test]
fn servers_selector_uses_the_rail_and_never_connects_on_open() {
    use uniterm_core::Rect;
    let (mut fixture, directory) = Fixture::start();
    let rail = uniterm_proto::MachineRail {
        size: (80, 24),
        body: Rect::new(0, 1, 23, 22),
        cards: (0..6).map(|n| Rect::new(0, 3 + n * 3, 23, 2)).collect(),
        local: Rect::new(0, 23, 12, 1),
        selector: b"\x1b[22;1H + Add   Manage Connect\x1b[24;1H   Local      Servers  \x1b[0m"
            .to_vec(),
        buttons: vec![
            Rect::new(0, 21, 7, 1),
            Rect::new(8, 21, 7, 1),
            Rect::new(16, 21, 7, 1),
        ],
        enable_connect: b"\x1b[22;17HConnect".to_vec(),
    };
    let frame = encode_frame(&(ServerMessage::MachineNavigation { local: false }, rail));
    fixture.stream.write_all(&frame).unwrap();
    fixture.wait_screen("No servers");
    fixture.wait_screen("Manage");
    fixture.assert_idle();
    fixture.render();
    fixture.drain();
    assert!(fixture.screen.dump_text().contains("No servers"));
    // Both button gaps, disabled Connect and the divider are inert.
    for (x, y) in [(8, 22), (16, 22), (23, 22), (23, 23)] {
        fixture.send(format!("\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m").as_bytes());
    }
    fixture.assert_idle();
    assert!(fixture.screen.dump_text().contains("No servers"));
    fixture.click_text("Add");
    fixture.wait_screen("Add Server");
    fixture.render();
    fixture.assert_idle();
    for label in ["SERVERS 0", "Local      Servers", "Add Server"] {
        let screen = fixture.screen.dump_text();
        assert!(screen.contains(label), "missing {label}: {screen}");
    }
    fixture.click_text("Esc Cancel");
    fixture.drain();
    assert!(!fixture.screen.dump_text().contains("Add Server"));
    assert!(!fixture.screen.dump_text().contains("Saved servers"));
    // Outside clicks leave the picker selected and never reach the Pane.
    fixture.send(b"\x1b[<0;80;12M\x1b[<0;80;12m");
    fixture.assert_idle();
    fixture.click_text("Add");
    fixture.wait_screen("Add Server");
    fixture.send(b"Build\tbuild\r");
    fixture.wait_screen("Build  build / default");
    fixture.wait_screen("SERVERS 1");
    fixture.send(b"l");
    fixture.wait_screen(BACKGROUND);
    fixture.drain();
    fixture.stream.write_all(&frame).unwrap();
    fixture.wait_screen("SERVERS 1");
    fixture.wait_screen("Build");
    fixture.assert_idle();
    assert_eq!(fixture.screen.grid().get(1, 3).ch, '▸');
    assert_eq!(fixture.screen.grid().get(3, 4).ch, 'd');
    fixture.click_text("Local");
    fixture.wait_screen(BACKGROUND);
    fixture.assert_idle();
    assert!(!fixture.screen.dump_text().contains("Build"));
    fixture.stream.write_all(&frame).unwrap();
    fixture.wait_screen("SERVERS 1");
    fixture.click_text("Manage");
    fixture.wait_screen("Build  build / default");
    fixture.render();
    fixture.assert_idle();
    for label in ["SERVERS 1", "Manage", "Build  build / default"] {
        let screen = fixture.screen.dump_text();
        assert!(screen.contains(label), "missing {label}: {screen}");
    }
    fixture.click_text("Esc Close");
    fixture.drain();
    assert!(!fixture.screen.dump_text().contains("Saved servers"));
    fixture.wait_screen("SERVERS 1");
    fixture.send(b"m");
    fixture.wait_screen("Build  build / default");
    fixture.send(b"\x1b");
    fixture.drain();
    assert!(!fixture.screen.dump_text().contains("Saved servers"));
    fixture.send(b"aDraft");
    fixture.wait_screen("Draft█");
    fixture.resize(80, 24);
    fixture.drain();
    fixture.wait_screen("SERVERS 1");
    // Local behind the form must navigate, never insert an 'l' into the draft.
    fixture.click_text("Local");
    fixture.wait_screen(BACKGROUND);
    fixture.assert_idle();
    assert!(!fixture.screen.dump_text().contains("Draft"));
    assert!(!fixture.screen.dump_text().contains("SERVERS 1"));
    // Changed dimensions invalidate the host's click rectangles. Fall back
    // to the full Servers dialog while keeping an in-progress draft.
    fixture.stream.write_all(&frame).unwrap();
    fixture.wait_screen("SERVERS 1");
    fixture.click_text("Add");
    fixture.send(b"Resized");
    fixture.wait_screen("Resized█");
    fixture.resize(60, 20);
    fixture.drain();
    fixture.wait_screen("Resized█");
    fixture.send(b"\x1b");
    fixture.wait_screen("Build  build / default");
    fixture.assert_idle();
    assert!(!fixture.screen.dump_text().contains("SERVERS 1"));
    assert!(!directory.0.join("ssh-called").exists());
}
