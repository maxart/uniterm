//! "Move to..." re-homes the exact Tab a person chose, with its child Tabs
//! and live processes, into another Project of the same Workspace. A stale,
//! late or unsolicited choice changes nothing.
mod common;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uniterm_core::{PaneId, ProjectId};
use uniterm_proto::{
    encode_frame, ChromeMenu, ClientMessage, Command, FrameDecoder, MouseKind, ProjectInfo,
    ServerMessage, SplitAxis, TabMoveDestination, TabMoveSource,
};
use uniterm_server::{Server, Terminal};

const COLS: u16 = 100;
const ROWS: u16 = 30;

struct Client {
    stream: UnixStream,
    decoder: FrameDecoder,
    screen: Terminal,
    request: u64,
}

type Offer = (
    Option<TabMoveSource>,
    Vec<TabMoveDestination>,
    Option<String>,
);

impl Client {
    fn connect(socket: &Path) -> Self {
        let mut stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        stream
            .write_all(&encode_frame(&ClientMessage::Attach {
                term: "xterm".into(),
                cols: COLS,
                rows: ROWS,
            }))
            .unwrap();
        let mut client = Self {
            stream,
            decoder: FrameDecoder::new(),
            screen: Terminal::new(COLS, ROWS),
            request: 0,
        };
        client.until("first frame", |_, screen| {
            screen.dump_text().contains("SHELL_READY")
        });
        client.state();
        client
    }

    fn send(&mut self, message: &ClientMessage) {
        self.stream.write_all(&encode_frame(message)).unwrap();
    }

    fn until(&mut self, what: &str, mut done: impl FnMut(&ServerMessage, &Terminal) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut bytes = [0; 32768];
        while Instant::now() < deadline {
            while let Some(message) = self.decoder.decode_server().unwrap() {
                if let ServerMessage::RenderOps(ops) = &message {
                    self.screen.feed(ops);
                }
                if done(&message, &self.screen) {
                    return;
                }
            }
            match self.stream.read(&mut bytes) {
                Ok(0) => panic!("unexpected close waiting for {what}"),
                Ok(n) => self.decoder.push(&bytes[..n]),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) => {}
                Err(error) => panic!("{error}"),
            }
        }
        panic!("missing {what}: {}", self.screen.dump_text());
    }

    /// The hierarchy after every earlier request was handled, in wire order.
    fn state(&mut self) -> (ProjectId, Vec<ProjectInfo>) {
        self.send(&ClientMessage::WorkspaceState);
        let mut reply = None;
        self.until("hierarchy", |message, _| match message {
            ServerMessage::Workspace {
                active_project,
                projects,
                ..
            } => {
                reply = Some((*active_project, projects.clone()));
                true
            }
            _ => false,
        });
        reply.unwrap()
    }

    /// `(tabs, panes)` per Project, in Project order.
    fn shape(&mut self) -> (ProjectId, Vec<(u32, u32)>) {
        let (active, projects) = self.state();
        (active, projects.iter().map(|p| (p.tabs, p.panes)).collect())
    }

    fn command(&mut self, command: Command) {
        self.send(&ClientMessage::Command(command));
        self.state();
    }

    fn offer(&mut self, clicked: bool) -> Offer {
        self.request += 1;
        let asked = self.request;
        self.send(&ClientMessage::TabMoveTargets {
            clicked,
            request: asked,
        });
        let mut reply = None;
        self.until("move offer", |message, _| match message {
            ServerMessage::TabMoveTargets {
                request,
                source,
                projects,
                error,
            } => {
                assert_eq!(*request, asked, "the offer echoes its request");
                reply = Some((source.clone(), projects.clone(), error.clone()));
                true
            }
            _ => false,
        });
        reply.unwrap()
    }

    fn pick(&mut self, pane: PaneId, from: ProjectId, project: ProjectId) -> Option<String> {
        self.send(&ClientMessage::TabMoveToProject {
            pane,
            from,
            project,
        });
        let mut reply = None;
        self.until("move result", |message, _| match message {
            ServerMessage::TabMovedToProject { error } => {
                reply = Some(error.clone());
                true
            }
            _ => false,
        });
        reply.unwrap()
    }

    /// The first cell showing `text` on a chrome row, as a 1-based position.
    fn cell(&self, text: &str, row: u16) -> (u16, u16) {
        let line: Vec<char> = (0..COLS)
            .map(|x| self.screen.grid().get(x, row).ch)
            .collect();
        let needle: Vec<char> = text.chars().collect();
        let x = line
            .windows(needle.len())
            .position(|window| window == needle.as_slice())
            .unwrap_or_else(|| panic!("no {text:?} on row {row}: {}", self.screen.dump_text()));
        (x as u16 + 1, row + 1)
    }

    /// Right-click a Tab label and wait for the server to anchor its menu.
    fn right_click(&mut self, text: &str, row: u16) {
        let (x, y) = self.cell(text, row);
        self.send(&ClientMessage::Mouse {
            x,
            y,
            kind: MouseKind::RightClick,
        });
        self.until("tab menu", |message, _| {
            matches!(
                message,
                ServerMessage::OpenMenu {
                    menu: ChromeMenu::Tabs,
                    ..
                }
            )
        });
        self.state();
    }

    fn type_line(&mut self, text: &str) {
        self.send(&ClientMessage::Input(format!("{text}\n").into_bytes()));
        self.until(text, |_, screen| screen.dump_text().contains(text));
    }
}

/// A Workspace with Project 1 and a second Project "dest", viewing Project 1.
fn serve() -> (PathBuf, Client) {
    common::isolate_state();
    let root = common::socket_root().join(format!("tabmove-{}", common::unique_nonce()));
    std::fs::create_dir_all(&root).unwrap();
    let socket = root.join(format!("{}.sock", common::unique_workspace_name()));
    let server_socket = socket.clone();
    std::thread::spawn(move || {
        let (mut server, mut poll) = Server::bind(
            &server_socket,
            "/bin/sh",
            &["-c", "printf 'SHELL_READY\\n'; exec /bin/cat"],
            COLS,
            ROWS,
        )
        .unwrap();
        server.set_config(uniterm_core::Config {
            sidebar: false,
            ..uniterm_core::Config::default()
        });
        server.run(&mut poll).unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !socket.exists() {
        assert!(Instant::now() < deadline, "server did not bind");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut client = Client::connect(&socket);
    // Each of these answers with the hierarchy; wait for its own reply so a
    // later `state` never reads one that was already in flight.
    client.send(&ClientMessage::ProjectCreate {
        name: "dest".into(),
        root: "/tmp".into(),
    });
    client.until("second Project", |message, _| {
        matches!(message, ServerMessage::Workspace { projects, .. } if projects.len() == 2)
    });
    client.send(&ClientMessage::ProjectSwitch {
        project: ProjectId(1),
    });
    client.until("back on the first Project", |message, _| {
        matches!(message, ServerMessage::Workspace { active_project, .. } if *active_project == ProjectId(1))
    });
    assert_eq!(client.shape(), (ProjectId(1), vec![(1, 1), (1, 1)]));
    (socket, client)
}

#[test]
fn a_right_clicked_root_tab_moves_with_its_process_and_only_once() {
    let (_socket, mut client) = serve();
    client.command(Command::NewWindow);
    client.command(Command::Split(SplitAxis::LeftRight));
    client.type_line("MARK-TWO");
    client.command(Command::NewWindow);
    assert_eq!(client.shape(), (ProjectId(1), vec![(3, 4), (1, 1)]));

    // Right-click the second Tab while the third is the visible one.
    client.right_click("2:", 0);
    let (source, projects, error) = client.offer(true);
    let source = source.unwrap();
    assert_eq!(error, None);
    assert!(source.label.starts_with("2:"), "{source:?}");
    assert_eq!((source.project, source.children), (ProjectId(1), 0));
    assert_eq!(projects.len(), 1);
    assert_eq!(
        (projects[0].project, projects[0].name.as_str()),
        (ProjectId(2), "dest")
    );

    // Cancelling the picker sends nothing, and nothing has changed.
    assert_eq!(client.shape(), (ProjectId(1), vec![(3, 4), (1, 1)]));
    // The click was spent on that offer: the same menu cannot ask twice.
    let (again, _, refused) = client.offer(true);
    assert!(again.is_none() && refused.is_some());
    // That refusal also withdrew the offer, so the earlier choice is late.
    assert!(client
        .pick(source.pane, ProjectId(1), ProjectId(2))
        .is_some());
    assert_eq!(client.shape(), (ProjectId(1), vec![(3, 4), (1, 1)]));

    // A fresh right-click on the same Tab, then the real choice.
    client.right_click("2:", 0);
    let source = client.offer(true).0.unwrap();
    assert_eq!(client.pick(source.pane, ProjectId(1), ProjectId(2)), None);
    // Both Panes went with it; the view stays in the source Project.
    assert_eq!(client.shape(), (ProjectId(1), vec![(2, 2), (2, 3)]));
    // The same choice arriving again is refused and moves nothing back.
    assert!(client
        .pick(source.pane, ProjectId(1), ProjectId(2))
        .is_some());
    assert!(client
        .pick(source.pane, ProjectId(2), ProjectId(1))
        .is_some());
    assert_eq!(client.shape(), (ProjectId(1), vec![(2, 2), (2, 3)]));

    // The destination opens on the Tab it received: same screen, same process.
    client.send(&ClientMessage::ProjectSwitch {
        project: ProjectId(2),
    });
    client.until("moved tab", |_, screen| {
        screen.dump_text().contains("MARK-TWO")
    });
    client.type_line("STILL-ALIVE");
}

#[test]
fn the_last_tab_moves_and_leaves_a_fresh_shell_behind() {
    let (_socket, mut client) = serve();
    client.type_line("ONLY-TAB");
    // From the keyboard menu the active Tab is the one offered.
    let (source, _, error) = client.offer(false);
    let source = source.unwrap();
    assert_eq!(error, None);
    assert_eq!(client.pick(source.pane, ProjectId(1), ProjectId(2)), None);
    // Project 1 survives with one replacement Tab and remains in view.
    assert_eq!(client.shape(), (ProjectId(1), vec![(1, 1), (2, 2)]));
    // The replacement is an ordinary new shell, not the moved process.
    client.type_line("echo FRESH-SHELL");
    assert!(!client.screen.dump_text().contains("ONLY-TAB"));
    client.send(&ClientMessage::ProjectSwitch {
        project: ProjectId(2),
    });
    client.until("moved tab", |_, screen| {
        screen.dump_text().contains("ONLY-TAB")
    });
    client.type_line("MOVED-ALIVE");
}

#[test]
fn a_changed_or_dismissed_tab_is_never_replaced_by_another() {
    let (socket, mut client) = serve();
    client.command(Command::NewWindow);
    client.command(Command::Split(SplitAxis::LeftRight));
    let before = (ProjectId(1), vec![(2, 3), (1, 1)]);
    assert_eq!(client.shape(), before);

    // The anchor Pane leaves its Tab for a new one while the picker is open:
    // the Pane is still in the same Project, but it is no longer that Tab.
    let source = client.offer(false).0.unwrap();
    let control = socket.with_extension("control.sock");
    let workspace = socket.file_stem().unwrap().to_str().unwrap().to_string();
    let mut stream = UnixStream::connect(&control).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    serde_json::to_writer(
        &mut stream,
        &uniterm_proto::ControlRequest {
            version: uniterm_proto::CONTROL_API_VERSION,
            id: 1,
            workspace,
            command: uniterm_proto::ControlCommand::PaneMove {
                pane: source.pane,
                project: ProjectId(1),
                tab: None,
            },
        },
    )
    .unwrap();
    stream.write_all(b"\n").unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(&stream), &mut line).unwrap();
    assert!(
        line.contains("\"response\"") && !line.contains("\"error\":{"),
        "{line}"
    );
    let after_split = (ProjectId(1), vec![(3, 3), (1, 1)]);
    assert_eq!(client.shape(), after_split);
    assert!(client
        .pick(source.pane, ProjectId(1), ProjectId(2))
        .is_some());
    assert_eq!(client.shape(), after_split);

    // A right-click pin does not survive typing, so a later keyboard menu
    // gets the active Tab and a late context request gets nothing.
    client.right_click("1:", 0);
    client.send(&ClientMessage::Input(b"x".to_vec()));
    let (pinned, _, refused) = client.offer(true);
    assert!(pinned.is_none() && refused.is_some());
    client.right_click("1:", 0);
    client.command(Command::NextWindow);
    let keyboard = client.offer(false).0.unwrap();
    assert!(!keyboard.label.starts_with("1:"), "{keyboard:?}");
    // And the pin the keyboard request cleared cannot be used afterwards.
    assert!(client.offer(true).0.is_none());

    // A pinned Tab that closes is refused, not redirected to its neighbour.
    client.right_click("3:", 0);
    client.command(Command::KillWindow);
    assert!(client.offer(true).0.is_none());

    // A destination removed under an open picker is refused.
    let source = client.offer(false).0.unwrap();
    client.send(&ClientMessage::ProjectRemove {
        project: ProjectId(2),
        confirmed: true,
    });
    let (_, projects) = client.state();
    assert_eq!(projects.len(), 1);
    assert!(client
        .pick(source.pane, ProjectId(1), ProjectId(2))
        .is_some());
    assert_eq!(client.state().1.len(), 1);
}

#[test]
fn a_changed_subtree_requires_a_fresh_move_offer() {
    let (socket, mut first) = serve();
    let mut second = Client::connect(&socket);
    let source = first.offer(false).0.unwrap();
    assert_eq!(source.children, 0);
    second.command(Command::NewStackTab);
    assert!(first
        .pick(source.pane, source.project, ProjectId(2))
        .is_some());
    assert_eq!(first.shape(), (ProjectId(1), vec![(2, 2), (1, 1)]));

    first.right_click("1:", 0);
    let source = first.offer(true).0.unwrap();
    assert_eq!(source.children, 1);
    second.command(Command::Split(SplitAxis::LeftRight));
    assert!(first
        .pick(source.pane, source.project, ProjectId(2))
        .is_some());
    assert_eq!(first.shape(), (ProjectId(1), vec![(2, 3), (1, 1)]));
}

#[test]
fn a_stack_moves_whole_from_its_root_and_alone_from_a_child() {
    let (_socket, mut client) = serve();
    client.command(Command::NewWindow);
    client.command(Command::NewStackTab);
    client.type_line("CHILD-TAB");
    assert_eq!(client.shape(), (ProjectId(1), vec![(3, 3), (1, 1)]));

    // The child in the stack row moves alone and becomes a top-level Tab.
    client.right_click("3:", 1);
    let child = client.offer(true).0.unwrap();
    assert_eq!(child.children, 0);
    assert_eq!(client.pick(child.pane, ProjectId(1), ProjectId(2)), None);
    assert_eq!(client.shape(), (ProjectId(1), vec![(2, 2), (2, 2)]));

    // A root Tab takes its child Tabs along.
    client.command(Command::NewStackTab);
    assert_eq!(client.shape(), (ProjectId(1), vec![(3, 3), (2, 2)]));
    client.right_click("2:", 0);
    let root = client.offer(true).0.unwrap();
    assert_eq!(root.children, 1);
    assert_eq!(client.pick(root.pane, ProjectId(1), ProjectId(2)), None);
    assert_eq!(client.shape(), (ProjectId(1), vec![(1, 1), (4, 4)]));
    // The stack link survived inside the destination: its row is drawn there.
    client.send(&ClientMessage::ProjectSwitch {
        project: ProjectId(2),
    });
    client.until("stack row", |_, screen| {
        let row: String = (0..COLS).map(|x| screen.grid().get(x, 1).ch).collect();
        row.contains("3:") && row.contains("4:")
    });
}
