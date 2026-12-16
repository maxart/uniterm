//! Project Tab labels, Settings, first attach and live agent attention.
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};
use uniterm_core::{Config, TabLabelAlignment};
use uniterm_proto::{
    encode_frame, ClientMessage, Command, FrameDecoder, MouseKind, ServerMessage, SettingsPatch,
    SettingsSnapshot,
};
use uniterm_server::{Server, Terminal};

mod common;

// Both scenarios save Settings through the process-wide XDG paths.
static WORKSPACE_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Client {
    stream: UnixStream,
    decoder: FrameDecoder,
    screen: Terminal,
    render_bytes: usize,
    screen_clears: usize,
    pane_order: Option<Vec<(u64, u32)>>,
    settings: Option<(SettingsSnapshot, bool, Option<String>)>,
}

impl Client {
    fn attach(socket: &Path) -> Self {
        common::wait_for_socket(socket);
        let stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let mut client = Self {
            stream,
            decoder: FrameDecoder::new(),
            screen: Terminal::new(120, 24),
            render_bytes: 0,
            screen_clears: 0,
            pane_order: None,
            settings: None,
        };
        client.send(ClientMessage::Attach {
            term: "xterm-256color".into(),
            cols: 120,
            rows: 24,
        });
        client.until(|client| client.settings.is_some() && client.render_bytes > 0);
        client
    }

    fn send(&mut self, message: ClientMessage) {
        self.stream.write_all(&encode_frame(&message)).unwrap();
    }

    fn read(&mut self) {
        let mut bytes = [0; 32768];
        match self.stream.read(&mut bytes) {
            Ok(0) => panic!("server disconnected"),
            Ok(n) => self.decoder.push(&bytes[..n]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(error) => panic!("{error}"),
        }
        while let Some(message) = self.decoder.decode_server().unwrap() {
            match message {
                ServerMessage::RenderOps(ops) => {
                    self.render_bytes += ops.len();
                    if ops.windows(4).any(|bytes| bytes == b"\x1b[2J") {
                        self.screen_clears += 1;
                    }
                    self.screen.feed(&ops);
                }
                ServerMessage::Panes { panes, .. } => {
                    let mut entries: Vec<_> = panes.into_iter().map(|p| (p.id.0, p.tab)).collect();
                    entries.sort_unstable();
                    self.pane_order = Some(entries);
                }
                ServerMessage::Settings {
                    settings,
                    saved,
                    error,
                } => {
                    self.settings = Some((*settings, saved, error));
                }
                _ => {}
            }
        }
    }

    fn until(&mut self, ready: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready(self) {
            assert!(
                Instant::now() < deadline,
                "screen: {}",
                self.screen.dump_text()
            );
            self.read();
        }
    }

    fn pane_order(&mut self) -> Vec<(u64, u32)> {
        self.pane_order = None;
        self.send(ClientMessage::PaneList);
        self.until(|c| c.pane_order.is_some());
        self.pane_order.take().unwrap()
    }

    fn apply(&mut self, value: &str) {
        self.settings = None;
        self.send(ClientMessage::SettingsApply(SettingsPatch {
            tab_label_alignment: Some(value.into()),
            ..Default::default()
        }));
        self.until(|client| {
            client
                .settings
                .as_ref()
                .is_some_and(|(_, saved, error)| *saved || error.is_some())
        });
    }

    fn apply_widths(&mut self, tabs: Option<u16>, sub_tabs: Option<u16>) {
        self.apply_patch(SettingsPatch {
            tab_widths: uniterm_proto::TabWidthPatch { tabs, sub_tabs },
            ..Default::default()
        });
    }

    fn apply_patch(&mut self, patch: SettingsPatch) {
        self.settings = None;
        self.stream.write_all(&patch.encode_apply()).unwrap();
        self.until(|client| {
            client
                .settings
                .as_ref()
                .is_some_and(|(_, saved, error)| *saved || error.is_some())
        });
    }

    fn mouse(&mut self, x: u16, y: u16, kind: MouseKind) {
        self.send(ClientMessage::Mouse {
            x: x + 1,
            y: y + 1,
            kind,
        });
    }

    fn click(&mut self, x: u16, y: u16) {
        self.send(ClientMessage::Mouse {
            x: x + 1,
            y: y + 1,
            kind: MouseKind::Click,
        });
    }

    fn row(&self, x: u16, y: u16, width: u16) -> String {
        (x..x + width)
            .map(|x| self.screen.grid().get(x, y).ch)
            .collect()
    }
}

fn start(socket: &Path, config: Config, program: &'static str) -> std::thread::JoinHandle<()> {
    let socket = socket.to_owned();
    std::thread::spawn(move || {
        let (mut server, mut poll) = Server::bind(&socket, program, &[], 120, 24).unwrap();
        server.set_config(config);
        server.run(&mut poll).unwrap();
    })
}

fn aligned(label: &str, width: usize, alignment: TabLabelAlignment) -> String {
    let remaining = width - label.len();
    let leading = match alignment {
        TabLabelAlignment::Left => 1,
        TabLabelAlignment::Center => remaining / 2,
        TabLabelAlignment::Right => remaining - 1,
    };
    format!(
        "{}{}{}",
        " ".repeat(leading),
        label,
        " ".repeat(remaining - leading)
    )
}

#[test]
fn project_tab_alignment_settings_persist_attach_and_preserve_geometry() {
    let _workspace = WORKSPACE_TEST.lock().unwrap();
    common::isolate_state();
    let directory = common::temp_dir("tab-align");
    std::env::set_var("XDG_CONFIG_HOME", directory.join("config"));
    std::env::set_var("XDG_RUNTIME_DIR", &directory);
    let config_path = directory.join("config/uniterm/uniterm.conf");
    let sockets =
        common::socket_root().join(format!("ut-align-{}", common::unique_workspace_name()));
    std::fs::create_dir_all(&sockets).unwrap();
    let socket = sockets.join(format!("{}.sock", common::unique_workspace_name()));
    let server = start(&socket, Config::default(), "/bin/cat");
    let mut client = Client::attach(&socket);
    assert_eq!(
        client.settings.as_ref().unwrap().0.tab_label_alignment,
        "center"
    );
    client.send(ClientMessage::RenameWindow {
        name: "Root".into(),
    });
    client.send(ClientMessage::Command(Command::NewStackTab));
    client.send(ClientMessage::RenameWindow {
        name: "Child".into(),
    });
    client.until(|client| client.row(24, 1, 60).contains("2:Child"));

    // The unchanged 60-cell center area has a 57-cell root slot, two
    // 29/28-cell stack slots, and a three-cell plus control in each row.
    let outside = |client: &Client| {
        (0..24)
            .flat_map(|y| {
                (0..120).filter_map(move |x| {
                    (!(24..81).contains(&x) || y > 1).then_some(client.screen.grid().get(x, y))
                })
            })
            .collect::<Vec<_>>()
    };
    let original_outside = outside(&client);
    let root_style = client.screen.grid().get(24, 0);
    let inactive_style = client.screen.grid().get(24, 1);
    let active_style = client.screen.grid().get(53, 1);
    let mut saved_config = Config::default();
    for alignment in [
        TabLabelAlignment::Center,
        TabLabelAlignment::Left,
        TabLabelAlignment::Right,
    ] {
        client.apply(alignment.name());
        let (settings, saved, error) = client.settings.as_ref().unwrap();
        assert_eq!(settings.tab_label_alignment, alignment.name());
        assert!(*saved, "config was not saved: {error:?}");
        assert!(error.is_none());
        client.until(|client| {
            client.row(24, 0, 57) == aligned("1:Root", 57, alignment)
                && client.row(24, 1, 29) == aligned("1:Root", 29, alignment)
                && client.row(53, 1, 28) == aligned("2:Child", 28, alignment)
        });
        assert_eq!(
            outside(&client),
            original_outside,
            "unrelated cells changed"
        );
        for (y, x, width, style) in [
            (0, 24, 57, root_style),
            (1, 24, 29, inactive_style),
            (1, 53, 28, active_style),
        ] {
            for col in x..x + width {
                let cell = client.screen.grid().get(col, y);
                assert_eq!(
                    (cell.fg, cell.bg, cell.attrs),
                    (style.fg, style.bg, style.attrs)
                );
            }
        }
        saved_config = Config::parse(&std::fs::read_to_string(&config_path).unwrap());
        assert_eq!(saved_config.tab_label_alignment, alignment);

        let mut second = Client::attach(&socket);
        assert_eq!(
            second.settings.as_ref().unwrap().0.tab_label_alignment,
            alignment.name()
        );
        second.until(|second| second.row(24, 1, 57) == client.row(24, 1, 57));
        assert_eq!(second.row(24, 0, 60), client.row(24, 0, 60));
        drop(second);

        // Click the same slot edges regardless of where their text landed.
        client.click(24, 1);
        client.until(|client| client.screen.grid().get(24, 1).bg == active_style.bg);
        client.click(80, 1);
        client.until(|client| client.screen.grid().get(53, 1).bg == active_style.bg);
        assert_eq!(outside(&client), original_outside);

        // Consume the asynchronous save acknowledgement and prove no render
        // bytes arrive for selecting the current choice or subsequent idle.
        let bytes = client.render_bytes;
        client.send(ClientMessage::RenameWindow {
            name: " Child ".into(),
        });
        client.pane_order();
        assert_eq!(
            client.render_bytes, bytes,
            "unchanged name emitted RenderOps"
        );
        client.apply(alignment.name());
        assert_eq!(
            client.render_bytes, bytes,
            "no-op setting emitted RenderOps"
        );
        client.read();
        assert_eq!(client.render_bytes, bytes, "no-op armed a delayed repaint");
    }
    let bytes = client.render_bytes;
    client.apply("middle");
    let (settings, saved, error) = client.settings.as_ref().unwrap();
    assert_eq!(settings.tab_label_alignment, "right");
    assert!(!saved && error.is_some());
    assert_eq!(client.render_bytes, bytes);
    assert_eq!(
        Config::parse(&std::fs::read_to_string(&config_path).unwrap()),
        saved_config
    );

    // Fixed plus targets still create one child and one root Tab.
    client.click(82, 1);
    client.until(|client| client.row(24, 1, 60).contains("3:"));
    client.click(82, 0);
    client.until(|client| client.row(24, 0, 60).contains('4'));
    // Root selection still owns the entire rectangle, including its padding.
    client.click(24, 0);
    client.until(|client| client.row(24, 1, 60).contains("2:Child"));

    // Both root and child labels use the same narrow grapheme/ellipsis rule.
    let unicode_name = "界e\u{301}👩‍💻界界界界界界界界界界界界界界界界界界界界界界";
    client.send(ClientMessage::Command(Command::SelectWindow(0)));
    client.send(ClientMessage::RenameWindow {
        name: unicode_name.into(),
    });
    client.send(ClientMessage::Command(Command::SelectWindow(1)));
    client.send(ClientMessage::RenameWindow {
        name: unicode_name.into(),
    });
    client
        .until(|client| client.row(24, 0, 29).contains('…') && client.row(43, 1, 19).contains('…'));
    for alignment in TabLabelAlignment::ALL {
        client.apply(alignment.name());
        client.until(|client| client.row(24, 0, 29).contains('…'));
        // Two full-width names on adjacent stack tabs keep one cell
        // each. The top-level tab has the same inset at both edges.
        assert_eq!(client.row(42, 1, 2), "  ");
        for (x, y) in [(24, 0), (52, 0), (24, 1), (61, 1)] {
            assert_eq!(client.screen.grid().get(x, y).ch, ' ');
        }
        // Grapheme clusters remain intact in the terminal's cell storage.
        for y in [0, 1] {
            assert!(client.row(24, y, 57).contains('界'));
            assert!(client.row(24, y, 57).contains('…'));
            let grid = client.screen.grid();
            let cells: Vec<_> = (24..81)
                .map(|x| grid.cell_text_owned(grid.get(x, y)))
                .collect();
            assert!(cells.iter().any(|text| text == "e\u{301}"));
            assert!(cells.iter().any(|text| text == "👩‍💻"));
        }
        assert_eq!(client.row(81, 0, 3), " + ");
        assert_eq!(client.row(81, 1, 3), " + ");
    }
    client.send(ClientMessage::KillServer);
    server.join().unwrap();
    drop(client);

    // Load the actual persisted setting for another server's first attach.
    let persisted = Config::parse(&std::fs::read_to_string(&config_path).unwrap());
    assert_eq!(persisted.tab_label_alignment, TabLabelAlignment::Right);
    let restored_socket = sockets.join(format!("{}.sock", common::unique_workspace_name()));
    let restored = start(&restored_socket, persisted, "/bin/cat");
    let mut attached = Client::attach(&restored_socket);
    assert_eq!(
        attached.settings.as_ref().unwrap().0.tab_label_alignment,
        "right"
    );
    attached.send(ClientMessage::RenameWindow {
        name: "Saved".into(),
    });
    attached
        .until(|client| client.row(24, 0, 57) == aligned("1:Saved", 57, TabLabelAlignment::Right));
    attached.send(ClientMessage::KillServer);
    restored.join().unwrap();
    std::fs::remove_dir_all(directory).unwrap();
    std::fs::remove_dir_all(sockets).unwrap();
}

#[test]
fn custom_tab_minimums_scroll_each_row_independently_and_persist() {
    use uniterm_core::StatusPosition;
    use uniterm_proto::TabWidths;

    let _workspace = WORKSPACE_TEST.lock().unwrap();
    common::isolate_state();
    let directory = common::temp_dir("tab-width");
    std::env::set_var("XDG_CONFIG_HOME", directory.join("config"));
    std::env::set_var("XDG_RUNTIME_DIR", &directory);
    for (position, root, stack) in [
        (StatusPosition::Top, 0, 1),
        (StatusPosition::Bottom, 23, 22),
    ] {
        let socket = directory.join(format!("{}.sock", common::unique_workspace_name()));
        let server = start(
            &socket,
            Config {
                status_position: position,
                auto_tab_names: false,
                ..Config::default()
            },
            "/bin/cat",
        );
        let mut client = Client::attach(&socket);
        let initial = TabWidths {
            tabs: 8,
            sub_tabs: 8,
        };
        assert_eq!(
            client.settings.as_ref().unwrap().0.tab_widths,
            Some(initial)
        );
        for (index, name) in ["Alpha", "Beta", "Gamma"].into_iter().enumerate() {
            if index > 0 {
                client.send(ClientMessage::Command(Command::NewWindow));
            }
            client.send(ClientMessage::RenameWindow { name: name.into() });
        }
        for name in ["Delta", "Echo"] {
            client.send(ClientMessage::Command(Command::NewStackTab));
            client.send(ClientMessage::RenameWindow { name: name.into() });
        }
        client.until(|c| c.row(24, stack, 57).contains("Echo"));
        assert!(client.row(24, root, 57).contains("Alpha"));
        // A single compound Settings edit uses the new rail and strip geometry.
        for (rail, width) in [(40, 16), (24, 8)] {
            client.apply_patch(SettingsPatch {
                sidebar_width: Some(rail),
                tab_widths: uniterm_proto::TabWidthPatch {
                    tabs: Some(width),
                    sub_tabs: None,
                },
                ..Default::default()
            });
            client.until(|c| c.row(rail, root, 84 - rail).contains("Gamma"));
        }
        client.apply_widths(Some(32), None);
        client.until(|c| c.row(24, root, 3) == " < " && c.row(27, root, 32).contains("Gamma"));
        assert!(client.row(24, stack, 57).contains("Delta"));
        client.apply_widths(None, Some(38));
        client.until(|c| c.row(27, stack, 38).contains("Echo"));
        for y in [root, stack] {
            assert_eq!(client.row(24, y, 3), " < ");
            assert_eq!(client.row(78, y, 6), " >  + ");
        }

        // Hidden strips defer following focus until Today gives them their rows back.
        client.send(ClientMessage::Command(Command::Today));
        client.until(|c| !c.row(27, root, 32).contains("Gamma"));
        client.apply_widths(Some(33), Some(39));
        client.send(ClientMessage::Input(b"q".to_vec()));
        client.until(|c| {
            c.row(27, root, 32).contains("Gamma") && c.row(27, stack, 38).contains("Echo")
        });
        client.apply_widths(Some(32), Some(38));

        // Scroll the root row without selecting a different stack, then scroll
        // the stack row and click its visible right arrow back to its last tab.
        client.mouse(40, root, MouseKind::WheelLeft);
        client.until(|c| c.row(27, root, 32).contains("Beta"));
        assert!(client.row(27, stack, 38).contains("Echo"));
        client.mouse(40, stack, MouseKind::WheelUp);
        client.until(|c| c.row(27, stack, 38).contains("Delta"));
        assert!(client.row(27, root, 32).contains("Beta"));
        client.click(79, stack);
        client.until(|c| c.row(27, stack, 38).contains("Echo"));
        client.mouse(40, root, MouseKind::WheelRight);
        client.until(|c| c.row(27, root, 32).contains("Gamma"));
        client.click(25, root);
        client.until(|c| c.row(27, root, 32).contains("Beta"));

        // Changing just the stack setting must leave the browsed root row alone.
        let mut observing = Client::attach(&socket);
        observing.settings = None;
        client.apply_widths(None, Some(37));
        observing.until(|c| {
            c.settings.as_ref().is_some_and(|(snapshot, _, _)| {
                snapshot.tab_widths.is_some_and(|w| w.sub_tabs == 37)
            })
        });
        assert!(observing.row(27, root, 32).contains("Beta"));
        drop(observing);
        client.apply_widths(None, Some(38));
        // A stack drag released over the adjacent pane scrollbar is cancelled.
        // A subsequent release over another Tab cannot drop the previous drag.
        client.send(ClientMessage::Command(Command::PaneLayout(
            uniterm_core::layout::PaneLayout::Scrolling,
        )));
        let original_order = client.pane_order();
        client.click(41, stack);
        let scrollbar = if position == StatusPosition::Top {
            23
        } else {
            21
        };
        client.mouse(42, scrollbar, MouseKind::Drag);
        client.mouse(42, scrollbar, MouseKind::Release);
        client.mouse(41, root, MouseKind::Release);
        assert_eq!(client.pane_order(), original_order);
        let bytes = client.render_bytes;
        client.apply_widths(Some(32), None);
        assert_eq!(client.render_bytes, bytes);
        client.apply_widths(Some(4), Some(0));
        assert!(client.settings.as_ref().unwrap().2.is_some());
        assert_eq!(client.render_bytes, bytes);
        let expected = Some(TabWidths {
            tabs: 32,
            sub_tabs: 38,
        });
        assert_eq!(client.settings.as_ref().unwrap().0.tab_widths, expected);
        let persisted = Config::parse(
            &std::fs::read_to_string(directory.join("config/uniterm/uniterm.conf")).unwrap(),
        );
        assert_eq!(
            (persisted.tab_min_width, persisted.sub_tab_min_width),
            (32, 38)
        );
        let other = Client::attach(&socket);
        assert_eq!(other.settings.as_ref().unwrap().0.tab_widths, expected);
        assert!(other.row(27, root, 32).contains("Beta"));
        drop(other);
        client.click(36, root);
        client.until(|c| c.row(24, stack, 57).trim().is_empty());
        // Moving the viewport between press and stationary release must not
        // turn a click into a persisted Tab move.
        client.mouse(36, root, MouseKind::WheelRight);
        client.until(|c| c.row(27, root, 32).contains("Gamma"));
        client.mouse(36, root, MouseKind::Release);
        assert_eq!(client.pane_order(), original_order);
        client.send(ClientMessage::KillServer);
        server.join().unwrap();
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn stack_and_project_markers_follow_the_agent_that_needs_attention() {
    use uniterm_core::{AgentStatus, PaneId, ProjectId};

    let _workspace = WORKSPACE_TEST.lock().unwrap();
    common::isolate_state();
    let dir = common::temp_dir("attention");
    let socket = dir.join(format!("{}.sock", common::unique_workspace_name()));
    let server = start(
        &socket,
        Config {
            notifications: uniterm_core::NotificationDelivery::Off,
            notification_sound: uniterm_core::NotificationSound::Off,
            auto_tab_names: false,
            ..Config::default()
        },
        "/bin/sh",
    );
    let mut client = Client::attach(&socket);
    client.send(ClientMessage::ProjectRename {
        project: ProjectId(1),
        name: "Services".into(),
    });
    client.send(ClientMessage::RenameWindow {
        name: "Shell".into(),
    });
    client.send(ClientMessage::Command(Command::NewStackTab));
    client.send(ClientMessage::RenameWindow {
        name: "Build".into(),
    });
    let pane = PaneId(
        client
            .pane_order()
            .into_iter()
            .find(|(_, tab)| *tab == 2)
            .unwrap()
            .0,
    );
    client.send(ClientMessage::Command(Command::SelectWindow(0)));

    // Send real cooperative events to the child without bringing it forward.
    let announce = |provider: &str, event: &str| {
        format!("printf '\\033]777;notify;uniterm://cli-agent;{{\"agent\":\"{provider}\",\"event\":\"{event}\"}}\\007'\n").into_bytes()
    };
    let signal = |client: &mut Client, event: &str| {
        client.send(ClientMessage::PaneSend {
            pane,
            bytes: announce("codex", event),
        });
    };
    let active_bg = Config::default().theme.accent_muted;
    let expect = |client: &mut Client,
                  status: AgentStatus,
                  prefix: &str,
                  suffix: &str,
                  child_active: bool| {
        client.until(|client| {
            client.row(24, 0, 57).trim() == format!("{prefix}1:Shell")
                && client.row(24, 1, 29).trim() == "1:Shell"
                && client.row(53, 1, 28).trim() == format!("{prefix}2:Build")
                && client.row(0, 4, 23).trim() == format!("▸ Services{suffix}")
                && (client.screen.grid().get(53, 1).bg == active_bg) == child_active
                && (2..24).any(|row| {
                    client
                        .row(85, row, 35)
                        .trim_start()
                        .starts_with(status.label())
                })
        });
    };

    signal(&mut client, "session_start");
    signal(&mut client, "idle");
    expect(&mut client, AgentStatus::Idle, "", "", false);

    signal(&mut client, "permission_request");
    expect(&mut client, AgentStatus::Permission, "! ", " !1", false);
    client.click(53, 1);
    expect(&mut client, AgentStatus::Permission, "! ", " !1", true);
    signal(&mut client, "prompt_submit");
    expect(&mut client, AgentStatus::Working, "", "", true);
    signal(&mut client, "idle");
    expect(&mut client, AgentStatus::Idle, "", "", true);

    signal(&mut client, "prompt_submit");
    expect(&mut client, AgentStatus::Working, "", "", true);
    client.send(ClientMessage::Command(Command::SelectWindow(0)));
    expect(&mut client, AgentStatus::Working, "", "", false);
    client.send(ClientMessage::ProjectCreate {
        name: "Elsewhere".into(),
        root: dir.to_string_lossy().into_owned(),
    });
    client.until(|client| client.row(0, 7, 23).contains("▸ Elsewhere"));
    signal(&mut client, "idle");
    client.until(|client| client.row(0, 4, 23).trim() == "Services ●");
    client.send(ClientMessage::ProjectSwitch {
        project: ProjectId(1),
    });
    expect(&mut client, AgentStatus::Idle, "● ", " ●", false);

    // A question in the root outranks the completed child on the root strip.
    // The Project card retains both signals and each stack member keeps its own.
    client.send(ClientMessage::Input(announce("claude", "session_start")));
    client.send(ClientMessage::Input(announce("claude", "question")));
    client.until(|client| {
        client.row(24, 0, 57).trim() == "! 1:Shell"
            && client.row(24, 1, 29).trim() == "! 1:Shell"
            && client.row(53, 1, 28).trim() == "● 2:Build"
            && client.row(0, 4, 23).trim() == "▸ Services !1 ●"
    });
    client.send(ClientMessage::Input(announce("claude", "session_end")));
    expect(&mut client, AgentStatus::Idle, "● ", " ●", false);

    // Selecting the child in an unfocused terminal leaves the result unread.
    client.send(ClientMessage::FocusLost);
    client.send(ClientMessage::Command(Command::SelectWindow(1)));
    expect(&mut client, AgentStatus::Idle, "● ", " ●", true);
    client.send(ClientMessage::FocusGained);
    expect(&mut client, AgentStatus::Idle, "", "", true);

    // An unfocused viewer cannot clear a dot. A focused attachment sees
    // the live result on its very first frame and updates the other rail.
    client.send(ClientMessage::FocusLost);
    signal(&mut client, "prompt_submit");
    expect(&mut client, AgentStatus::Working, "", "", true);
    signal(&mut client, "idle");
    expect(&mut client, AgentStatus::Idle, "● ", " ●", true);
    let mut peer = Client::attach(&socket);
    assert_eq!(peer.row(53, 1, 28).trim(), "2:Build");
    expect(&mut client, AgentStatus::Idle, "", "", true);

    peer.send(ClientMessage::OverlayVisible { on: true });
    peer.pane_order();
    signal(&mut client, "prompt_submit");
    expect(&mut client, AgentStatus::Working, "", "", true);
    signal(&mut client, "idle");
    expect(&mut client, AgentStatus::Idle, "● ", " ●", true);
    let bytes = client.render_bytes;
    client.send(ClientMessage::FocusLost);
    client.pane_order();
    assert_eq!(client.render_bytes, bytes, "repeated focus loss repainted");
    peer.send(ClientMessage::OverlayVisible { on: false });
    expect(&mut client, AgentStatus::Idle, "", "", true);
    peer.send(ClientMessage::Detach);
    client.send(ClientMessage::FocusGained);
    client.pane_order();

    // The overview shows miniatures, so a completion stays unread even when
    // the selected tile belongs to this Pane. Both rails still react to it.
    let overview = |client: &Client| client.screen.dump_text().contains("┌ 2:Build ");
    client.send(ClientMessage::Command(Command::Overview));
    client.until(overview);
    let clears = client.screen_clears;
    for (event, prefix, suffix) in [
        ("permission_request", "! ", " !1"),
        ("prompt_submit", "", ""),
        ("idle", "● ", " ●"),
    ] {
        signal(&mut client, event);
        client.until(|client| {
            overview(client)
                && client.row(24, 0, 57).trim() == format!("{prefix}1:Shell")
                && client.row(53, 1, 28).trim() == format!("{prefix}2:Build")
                && client.row(0, 4, 23).trim() == format!("▸ Services{suffix}")
        });
    }
    assert_eq!(
        client.screen_clears, clears,
        "badge updates cleared the overview"
    );
    client.send(ClientMessage::Input(vec![0x1b]));
    expect(&mut client, AgentStatus::Idle, "", "", true);
    assert!(!overview(&client));
    client.send(ClientMessage::KillServer);
    server.join().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
