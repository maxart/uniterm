//! The opt-in combined Projects rail is one attachment's own projection: it
//! never reaches a peer, never targets a local Project from an external card,
//! and an unchanged projection costs no bytes.
mod common;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uniterm_core::{Color, ProjectId};
use uniterm_proto::{
    encode_frame, ChromeMenu, ClientMessage, CombinedProjectEntry, CombinedProjectSource,
    CombinedProjectsView, CombinedServerBadge, FrameDecoder, MouseKind, ServerMessage,
    SettingsPatch,
};
use uniterm_server::{Server, Terminal};

const COLS: u16 = 100;
const ROWS: u16 = 30;
const RAIL: u16 = 28;

struct Client {
    stream: UnixStream,
    decoder: FrameDecoder,
    screen: Terminal,
}

impl Client {
    fn connect(socket: &Path, remote: bool) -> Self {
        let mut stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        if remote {
            stream
                .write_all(&encode_frame(&ClientMessage::RemoteEnvironment {
                    search_path: Vec::new(),
                }))
                .unwrap();
        }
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
        };
        client.until("first frame", |_, screen| {
            screen.dump_text().contains("RAIL_READY") && screen.dump_text().contains("PROJECTS")
        });
        client.settle();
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

    /// Absorb the frames of an attach (this client's or a peer's) so that a
    /// later `quiet` proves silence about one specific action.
    fn settle(&mut self) {
        std::thread::sleep(Duration::from_millis(150));
        self.send(&ClientMessage::WorkspaceState);
        self.until("settled", |message, _| {
            matches!(message, ServerMessage::Workspace { .. })
        });
    }

    /// Ask for the hierarchy and require it to be the very next message: the
    /// preceding action produced no render bytes and no other reply.
    fn quiet(&mut self, what: &str) -> ProjectId {
        self.send(&ClientMessage::WorkspaceState);
        let mut active = None;
        self.until(what, |message, _| match message {
            ServerMessage::Workspace { active_project, .. } => {
                active = Some(*active_project);
                true
            }
            other => panic!("{what}: unexpected {other:?}"),
        });
        active.unwrap()
    }

    fn row_of(&self, text: &str) -> u16 {
        self.rail()
            .iter()
            .position(|line| line.contains(text))
            .unwrap_or_else(|| panic!("no rail row with {text:?}: {:#?}", self.rail()))
            as u16
    }

    fn rail(&self) -> Vec<String> {
        (0..ROWS)
            .map(|y| {
                (0..RAIL)
                    .map(|x| self.screen.grid().get(x, y).ch)
                    .collect::<String>()
            })
            .collect()
    }

    fn mouse(&mut self, row: u16, kind: MouseKind) {
        self.send(&ClientMessage::Mouse {
            x: 6,
            y: row + 1,
            kind,
        });
    }
}

fn badge(label: &str, icon: &str, color: &str) -> CombinedServerBadge {
    CombinedServerBadge {
        label: label.into(),
        icon: Some(icon.into()),
        color: Some(color.into()),
        local: false,
    }
}

fn entry(profile: u64, name: &str, badge: &CombinedServerBadge) -> CombinedProjectEntry {
    CombinedProjectEntry {
        source: CombinedProjectSource::Remote {
            profile_id: profile,
            workspace: "default".into(),
        },
        // Every host numbers its Projects from one, exactly like this server.
        project: ProjectId(1),
        name: name.into(),
        detail: format!("/srv/{name}"),
        attention: 0,
        badge: badge.clone(),
    }
}

fn view() -> CombinedProjectsView {
    CombinedProjectsView {
        current: CombinedServerBadge {
            label: "Local".into(),
            icon: None,
            color: None,
            local: true,
        },
        before: vec![entry(1, "kernel", &badge("Build", "◆", "blue"))],
        after: vec![entry(2, "train", &badge("GPU", "▲", "#ff8800"))],
    }
}

fn serve(combined: bool) -> PathBuf {
    common::isolate_state();
    let root = common::socket_root().join(format!("combined-{}", common::unique_nonce()));
    std::fs::create_dir_all(&root).unwrap();
    let socket = root.join(format!("{}.sock", common::unique_workspace_name()));
    let server_socket = socket.clone();
    std::thread::spawn(move || {
        let (mut server, mut poll) = Server::bind(
            &server_socket,
            "/bin/sh",
            &["-c", "printf 'RAIL_READY\\n'; exec /bin/cat"],
            COLS,
            ROWS,
        )
        .unwrap();
        server.set_config(uniterm_core::Config {
            sidebar: true,
            sidebar_width: RAIL,
            combined_projects: combined,
            ..uniterm_core::Config::default()
        });
        server.run(&mut poll).unwrap();
    });
    common::wait_for_socket(&socket);
    socket
}

#[test]
fn one_attachments_rail_is_isolated_actionable_and_free_when_unchanged() {
    let socket = serve(true);
    let mut a = Client::connect(&socket, false);
    let mut b = Client::connect(&socket, false);
    // B's attach repainted A; drain it so later silence is meaningful.
    a.settle();
    let plain = b.rail();
    // Even before external cards arrive the local preference owns the footer.
    assert!(!plain.iter().any(|line| line.contains("Servers")));
    let footer =
        if uniterm_core::Config::default().status_position == uniterm_core::StatusPosition::Top {
            ROWS - 1
        } else {
            ROWS - 2
        };
    for x in [1, RAIL - 1] {
        b.send(&ClientMessage::Mouse {
            x,
            y: footer + 1,
            kind: MouseKind::Click,
        });
        b.quiet("hidden selector must have no click targets");
    }

    a.send(&ClientMessage::CombinedProjects(Some(view())));
    a.until("combined rail", |_, screen| {
        let text = screen.dump_text();
        text.contains("kernel") && text.contains("train")
    });
    // The peer received nothing at all and keeps its ordinary rail.
    b.quiet("peer after another attachment's rail");
    assert_eq!(b.rail(), plain);

    // Host order is stable: before, this server's own Projects, after.
    let (kernel, train) = (a.row_of("kernel"), a.row_of("train"));
    let own = a.row_of("Local \u{00B7}") - 1;
    assert!(kernel < own && own < train, "{:#?}", a.rail());
    assert!(a.rail()[usize::from(kernel) + 1].contains("Build \u{00B7} /srv/kernel"));
    assert!(a.rail()[usize::from(train) + 1].contains("GPU \u{00B7} /srv/train"));
    // Each host keeps its own icon and color beside an identical Project id.
    let icon = |client: &Client, row: u16| client.screen.grid().get(2, row);
    assert_eq!(icon(&a, kernel).ch, '◆');
    assert_eq!(icon(&a, kernel).fg, Color::Rgb(0x62, 0xa0, 0xea));
    assert_eq!(icon(&a, train).ch, '▲');
    assert_eq!(icon(&a, train).fg, Color::Rgb(0xff, 0x88, 0x00));
    assert_eq!(icon(&a, own).ch, '●');
    // Padding belongs to the card: the divider column is intact on every row.
    for row in [kernel, kernel + 1, own, own + 1, train, train + 1] {
        assert_eq!(a.screen.grid().get(RAIL - 1, row).ch, '│', "row {row}");
    }

    // The same projection again is not a change: no repaint for anyone.
    a.send(&ClientMessage::CombinedProjects(Some(view())));
    a.quiet("identical rail");
    b.quiet("peer after an identical rail");

    // A click on an external card asks only this client to switch hosts and
    // leaves the local selection alone, even though the ids collide.
    a.mouse(train + 1, MouseKind::Click);
    a.until("select request", |message, _| {
        matches!(
            message,
            ServerMessage::CombinedProjectSelect {
                source: CombinedProjectSource::Remote { profile_id: 2, workspace },
                project: ProjectId(1),
            } if workspace == "default"
        )
    });
    assert_eq!(a.quiet("after select"), ProjectId(1));
    b.quiet("peer after a select");
    // The peer's click on the same row is its own geometry, not A's card.
    b.mouse(train, MouseKind::Click);
    b.quiet("peer click below its only Project");

    // An external card never opens a menu that would act on a local Project.
    a.mouse(kernel, MouseKind::RightClick);
    a.quiet("right-click on an external card");
    a.mouse(own, MouseKind::RightClick);
    a.until("own Project menu", |message, _| {
        matches!(
            message,
            ServerMessage::OpenMenu {
                menu: ChromeMenu::Project(ProjectId(1)),
                ..
            }
        )
    });

    // Clearing the rail restores the ordinary one for this attachment only.
    a.send(&ClientMessage::CombinedProjects(None));
    a.until("ordinary rail", |_, screen| {
        !screen.dump_text().contains("kernel")
    });
    assert_eq!(a.rail(), plain);
    b.quiet("peer after the rail was cleared");
}

#[test]
fn scrolling_and_unicode_hosts_keep_item_geometry_per_attachment() {
    let socket = serve(true);
    let mut a = Client::connect(&socket, false);
    let mut b = Client::connect(&socket, false);
    a.settle();
    let wide = badge("Büild-サーバー-with-a-very-long-label", "🚀", "pink");
    let mut rail = view();
    rail.after = (0..20)
        .map(|index| entry(2, &format!("proj{index:02}-プロジェクト"), &wide))
        .collect();
    a.send(&ClientMessage::CombinedProjects(Some(rail.clone())));
    a.until("long rail", |_, screen| screen.dump_text().contains("1-"));
    let first = a.rail();
    assert!(first.iter().any(|line| line.contains("/22")), "{first:#?}");
    // A two-cell icon and wide labels never push text past the divider.
    for row in 0..ROWS - 1 {
        if !first[usize::from(row)].trim().is_empty() {
            assert_eq!(a.screen.grid().get(RAIL - 1, row).ch, '│', "row {row}");
        }
    }
    let kernel = a.row_of("kernel");
    a.mouse(kernel, MouseKind::WheelDown);
    a.until("scrolled rail", |_, screen| {
        screen.dump_text().contains("2-")
    });
    assert!(!a.rail().iter().any(|line| line.contains("kernel")));
    b.quiet("peer after another attachment scrolled");
    // The click resolves through the scrolled rectangles, not the first page.
    // The first slot now holds this server's own, already active Project.
    assert!(a.rail()[usize::from(kernel) + 1].contains("Local \u{00B7}"));
    a.mouse(kernel, MouseKind::Click);
    a.quiet("click on the active Project");
    let external = a.row_of("proj00");
    assert_eq!(external, kernel + 3);
    a.mouse(external + 1, MouseKind::Click);
    a.until("click after scrolling", |message, _| {
        matches!(
            message,
            ServerMessage::CombinedProjectSelect {
                source: CombinedProjectSource::Remote { profile_id: 2, .. },
                ..
            }
        )
    });
    // Scrolling back to the top stops there without another frame.
    a.mouse(kernel, MouseKind::WheelUp);
    a.until("top again", |_, screen| {
        screen.dump_text().contains("kernel")
    });
    a.mouse(kernel, MouseKind::WheelUp);
    a.quiet("wheel at the top edge");
}

#[test]
fn the_local_setting_gates_local_attachments_and_ssh_clients_bring_their_own() {
    let socket = serve(false);
    let mut local = Client::connect(&socket, false);
    local.send(&ClientMessage::CombinedProjects(Some(view())));
    local.quiet("rail offered while the setting is off");
    assert!(!local.screen.dump_text().contains("kernel"));

    // An SSH attachment carries the preference of the machine it came from.
    let mut ssh = Client::connect(&socket, true);
    local.settle();
    ssh.send(&ClientMessage::CombinedProjects(Some(view())));
    ssh.until("SSH rail", |_, screen| {
        screen.dump_text().contains("kernel")
    });
    local.quiet("local peer after the SSH rail");

    assert!(!ssh.rail().iter().any(|row| row.contains("Servers")));
    assert!(local.rail().iter().any(|row| row.contains("Servers")));
    // Turning the setting on lets the local attachment opt in.
    local
        .stream
        .write_all(
            &SettingsPatch {
                combined_projects: Some(true),
                ..Default::default()
            }
            .encode_apply(),
        )
        .unwrap();
    local.until("setting saved", |message, _| {
        matches!(message, ServerMessage::Settings { settings, .. } if settings.combined_projects == Some(true))
    });
    assert!(!local.rail().iter().any(|row| row.contains("Servers")));
    local.send(&ClientMessage::CombinedProjects(Some(view())));
    local.until("local rail", |_, screen| {
        screen.dump_text().contains("kernel")
    });

    // Turning it off clears local rails at once and leaves the SSH one alone.
    local
        .stream
        .write_all(
            &SettingsPatch {
                combined_projects: Some(false),
                ..Default::default()
            }
            .encode_apply(),
        )
        .unwrap();
    local.until("rail cleared", |_, screen| {
        !screen.dump_text().contains("kernel")
    });
    assert!(local.rail().iter().any(|row| row.contains("Servers")));
    assert!(ssh.screen.dump_text().contains("kernel"));
}

#[test]
fn compact_server_picker_has_bounded_cards_and_the_native_selector() {
    for top in [true, false] {
        let socket = serve(false);
        let mut client = Client::connect(&socket, false);
        client.send(&ClientMessage::SettingsApply(SettingsPatch {
            status: Some(true),
            status_top: Some(top),
            sidebar_width: Some(16),
            ..Default::default()
        }));
        client.until("status position", |message,_| matches!(message,ServerMessage::Settings{settings,..} if settings.status_top==top && settings.sidebar_width==16));
        client.screen = Terminal::new(72, 8);
        client.send(&ClientMessage::Resize { cols: 72, rows: 8 });
        client.until("small rail", |_, s| s.dump_text().contains("Serv…"));
        let footer = if top { 7 } else { 6 };
        client.send(&ClientMessage::Mouse {
            x: 15,
            y: footer + 1,
            kind: MouseKind::Click,
        });
        client.until("selector trailer", |message, _| {
            let ServerMessage::MachineRail(rail) = message else {
                return false;
            };
            assert_eq!(rail.size, (72, 8));
            assert_eq!(rail.body, uniterm_core::Rect::new(0, u16::from(top), 15, 6));
            assert_eq!(rail.local, uniterm_core::Rect::new(0, footer, 8, 1));
            assert_eq!(
                rail.cards,
                [uniterm_core::Rect::new(0, u16::from(top) + 2, 15, 2)]
            );
            let mut screen = Terminal::new(72, 8);
            screen.feed(&rail.selector);
            let theme = uniterm_core::Config::default().theme;
            assert_eq!(screen.grid().get(0, footer).bg, theme.status_bg);
            assert_eq!(screen.grid().get(14, footer).bg, theme.accent_muted);
            assert_eq!(
                screen.grid().get(8, footer).attrs,
                uniterm_core::Attrs::BOLD
            );
            true
        });
        client.screen = Terminal::new(72, 7);
        client.send(&ClientMessage::Resize { cols: 72, rows: 7 });
        client.send(&ClientMessage::WorkspaceState);
        client.until("rail hidden", |m, _| {
            matches!(m, ServerMessage::Workspace { .. })
        });
        assert!(!client.screen.dump_text().contains("Serv…"));
        client.send(&ClientMessage::KillServer);
    }
}
