//! Day history is shared by CLI, the persistent view, and restart recovery.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use uniterm_proto::{encode_frame, ClientMessage, FrameDecoder, ServerMessage};
use uniterm_server::{Server, Terminal};
mod common;

struct Client {
    stream: UnixStream,
    decoder: FrameDecoder,
    screen: Terminal,
}
impl Client {
    fn send(&mut self, message: ClientMessage) {
        self.stream.write_all(&encode_frame(&message)).unwrap();
    }
    #[track_caller]
    fn until(&mut self, expected: impl Fn(&ServerMessage, &Terminal) -> bool) {
        self.until_with_timeout(Duration::from_secs(5), expected)
    }
    #[track_caller]
    fn until_with_timeout(
        &mut self,
        timeout: Duration,
        expected: impl Fn(&ServerMessage, &Terminal) -> bool,
    ) {
        let mut bytes = [0; 32768];
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            while let Some(message) = self.decoder.decode::<ServerMessage>().unwrap() {
                if let ServerMessage::RenderOps(ops) = &message {
                    self.screen.feed(ops);
                }
                if expected(&message, &self.screen) {
                    return;
                }
            }
            match self.stream.read(&mut bytes) {
                Ok(0) => panic!("server disconnected"),
                Ok(n) => self.decoder.push(&bytes[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) => {}
                Err(e) => panic!("{e}"),
            }
        }
        panic!("expected UI not received: {}", self.screen.dump_text());
    }
}

#[test]
fn today_cli_notes_live_view_and_restart_share_one_history() {
    let state = common::isolate_state();
    let runtime = common::socket_root().join(format!("today-cli-{}", std::process::id()));
    std::fs::create_dir_all(&runtime).unwrap();
    std::env::set_var("XDG_RUNTIME_DIR", &runtime);
    std::env::set_var("CODEX_HOME", &runtime);
    let workspace = common::unique_workspace_name();
    let socket = uniterm_server::server::default_socket_path(&workspace);
    let start = || {
        let socket = socket.clone();
        std::thread::spawn(move || {
            let (mut server, mut poll) = Server::bind(&socket, "/bin/sh", &[], 140, 30).unwrap();
            server.run(&mut poll).unwrap();
        })
    };
    let server = start();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !socket.exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let stream = UnixStream::connect(&socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut client = Client {
        stream,
        decoder: FrameDecoder::new(),
        screen: Terminal::new(140, 30),
    };
    client.send(ClientMessage::Attach {
        term: "xterm-256color".into(),
        cols: 140,
        rows: 30,
    });
    client.until(|_, screen| screen.dump_text().contains("PROJECTS"));
    let run = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_ut"))
            .args(args)
            .args(["-w", &workspace])
            .env("XDG_STATE_HOME", &state)
            .env("XDG_RUNTIME_DIR", &runtime)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    run(&["today", "note", "1", "Next: inspect the retry test"]);
    let before: serde_json::Value =
        serde_json::from_slice(&run(&["today", "list", "--json"])).unwrap();
    assert!(before["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["summary"] == "Next: inspect the retry test"));
    // Fill the old Pane, including cells the Today projection leaves blank.
    // A transition must replace that surface rather than diff against an empty Grid.
    client.send(ClientMessage::RenameWindow {
        name: "AGENT_TAB_ONLY".into(),
    });
    client.send(ClientMessage::Input(
        b"i=0; while [ $i -lt 80 ]; do printf 'PANE_ONLY_%s\\n' $i; i=$((i+1)); done\r".to_vec(),
    ));
    client.until(|_, screen| screen.dump_text().contains("PANE_ONLY_79"));
    run(&["today"]);
    client.until(|_, screen| {
        screen.dump_text().contains("TODAY") && screen.dump_text().contains("AGENT / PANE")
    });
    assert!(!client.screen.dump_text().contains("PANE_ONLY"));
    assert!(!client.screen.dump_text().contains("AGENT_TAB_ONLY"));
    // Cooperative children sharing one PTY get distinct identities and edges.
    client.send(ClientMessage::PaneSend {
        pane: uniterm_core::PaneId(1),
        bytes: b"printf '\\033]777;notify;uniterm://cli-agent;{\"agent\":\"codex\",\"event\":\"session_start\",\"session_id\":\"tree-parent\"}\\007\\033]777;notify;uniterm://cli-agent;{\"agent\":\"codex\",\"event\":\"session_start\",\"session_id\":\"tree-child\",\"parent_session_id\":\"tree-parent\"}\\007'\r".to_vec(),
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let day: serde_json::Value =
            serde_json::from_slice(&run(&["today", "list", "--json"])).unwrap();
        if day["entries"].as_array().unwrap().iter().any(|entry| {
            entry["session_id"] == "tree-child" && entry["parent_session_id"] == "tree-parent"
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "child ancestry never reached history"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    client.send(ClientMessage::Input(b"a".to_vec()));
    client.until(|_, screen| {
        screen.dump_text().contains("1 Timeline") && screen.dump_text().contains("tree-child")
    });
    let tree = client.screen.dump_text();
    assert!(tree.contains("tree-parent"));
    assert!(tree.contains("└─"));
    // Clicking the mode button uses the same action as the keyboard shortcut.
    let button = (0..30)
        .find_map(|y| {
            let row: String = (0..140)
                .map(|x| client.screen.grid().get(x, y).ch)
                .collect();
            row.find("2 Flow")
                .map(|byte| (row[..byte].chars().count() as u16, y))
        })
        .unwrap();
    client.send(ClientMessage::Mouse {
        x: button.0 + 1,
        y: button.1 + 1,
        kind: uniterm_proto::MouseKind::Click,
    });
    client.until(|_, screen| screen.dump_text().contains("Agent flow"));
    client.send(ClientMessage::Input(b"1".to_vec()));
    client.until(|_, screen| screen.dump_text().contains("AGENT / PANE"));
    client.send(ClientMessage::PaneSend {
        pane: uniterm_core::PaneId(1),
        bytes: b"printf '\\033]777;notify;uniterm://cli-agent;{\"agent\":\"codex\",\"event\":\"session_end\",\"session_id\":\"tree-child\",\"parent_session_id\":\"tree-parent\"}\\007'; printf 'CHILD_%s\\n' END_DONE\r".to_vec(),
    });
    client.send(ClientMessage::PaneWaitOutput {
        pane: uniterm_core::PaneId(1),
        needle: "CHILD_END_DONE".into(),
        timeout_ms: 3000,
    });
    client.until(|message, _| {
        matches!(
            message,
            ServerMessage::PaneOutputWaited { matched: true, .. }
        )
    });
    let parent: serde_json::Value =
        serde_json::from_slice(&run(&["agent", "explain", "1", "--json"])).unwrap();
    assert_eq!(
        parent["agents"][0]["details"]["session_id"], "tree-parent",
        "child exit must not unbind or replace its parent"
    );
    let rail_row = |y| {
        (0..23)
            .map(|x| client.screen.grid().get(x, y).ch)
            .collect::<String>()
    };
    assert!(rail_row(1).trim().is_empty(), "margin below Workspace");
    assert!(rail_row(2).contains("PROJECTS"));
    assert!(
        (1..30).all(|y| !rail_row(y).contains("Today")),
        "the left rail contains Projects only"
    );
    // Background PTY output is still read, but cannot paint over Today.
    client.send(ClientMessage::PaneSend {
        pane: uniterm_core::PaneId(1),
        bytes: b"printf 'HIDDEN_%s\\n' UPDATE\r".to_vec(),
    });
    client.send(ClientMessage::PaneWaitOutput {
        pane: uniterm_core::PaneId(1),
        needle: "HIDDEN_UPDATE".into(),
        timeout_ms: 3000,
    });
    client.until(|message, _| {
        matches!(
            message,
            ServerMessage::PaneOutputWaited { matched: true, .. }
        )
    });
    client.send(ClientMessage::PaneList);
    client.until(|message, _| matches!(message, ServerMessage::Panes { .. }));
    assert!(!client.screen.dump_text().contains("HIDDEN_UPDATE"));
    // Escape restores the same live Pane and its hidden output; re-entry clears it again.
    client.send(ClientMessage::Input(vec![27]));
    client.until(|_, screen| screen.dump_text().contains("HIDDEN_UPDATE"));
    assert!(client.screen.dump_text().contains("AGENT_TAB_ONLY"));
    client.send(ClientMessage::Command(uniterm_proto::Command::Today));
    client.until(|_, screen| screen.dump_text().contains("TODAY"));
    assert!(!client.screen.dump_text().contains("HIDDEN_UPDATE"));
    // The selected agent now shows its recorded Tab in Timeline. The
    // terminal Tab strip itself must still be gone.
    assert!(!client
        .screen
        .dump_text()
        .lines()
        .next()
        .unwrap()
        .contains("AGENT_TAB_ONLY"));
    assert!(client.screen.dump_text().contains("AGENT_TAB_ONLY"));
    // Button borders belong to the hit target, not just the label text.
    let date = before["date"].as_str().unwrap();
    let previous = before["previous"].as_str().unwrap();
    let nav_button = |screen: &Terminal, label: &str| {
        (0..screen.grid().height())
            .find_map(|y| {
                let row: String = (0..screen.grid().width())
                    .map(|x| screen.grid().get(x, y).ch)
                    .collect();
                if !row.contains('‹') || !row.contains("Today") {
                    return None;
                }
                row.find(label)
                    .map(|i| (row[..i].chars().count() as u16, y))
            })
            .expect("date navigation is visible")
    };
    let (x, y) = nav_button(&client.screen, "‹");
    client.send(ClientMessage::Mouse {
        x,
        y,
        kind: uniterm_proto::MouseKind::Click,
    });
    client.until(|_, screen| screen.dump_text().contains(previous));
    let (x, y) = nav_button(&client.screen, "Today");
    client.send(ClientMessage::Mouse {
        x,
        y,
        kind: uniterm_proto::MouseKind::Click,
    });
    client.until(|_, screen| screen.dump_text().contains(date));
    // A second client's first attach gets the selected high-level surface.
    let second_stream = UnixStream::connect(&socket).unwrap();
    second_stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut second = Client {
        stream: second_stream,
        decoder: FrameDecoder::new(),
        screen: Terminal::new(140, 30),
    };
    second.send(ClientMessage::Attach {
        term: "xterm-256color".into(),
        cols: 140,
        rows: 30,
    });
    second.until(|_, screen| screen.dump_text().contains("TODAY"));
    drop(second);
    client.send(ClientMessage::Input(b"n".to_vec()));
    client.send(ClientMessage::Input(b"Remember the second task".to_vec()));
    client.send(ClientMessage::Input(b"\r".to_vec()));
    // Ordered control query is a barrier behind the UI's annotation.
    client.send(ClientMessage::PaneList);
    client.until(|message, _| matches!(message, ServerMessage::Panes { .. }));
    let after: serde_json::Value =
        serde_json::from_slice(&run(&["today", "list", "--json"])).unwrap();
    assert!(after["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["summary"] == "Remember the second task"));
    let note_sequence = after["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["summary"] == "Remember the second task")
        .unwrap()["sequence"]
        .clone();
    // The manager receives a distinct endpoint with enforced read-only scope.
    let manager_socket = socket
        .parent()
        .unwrap()
        .join("manager")
        .join(socket.file_name().unwrap());
    use uniterm_proto::{ControlCommand, ControlFrame, ControlRequest, ControlResult};
    let manager_day = uniterm_client::control_request(
        &manager_socket,
        ControlCommand::TimelineQuery {
            date: "today".into(),
            filter: String::new(),
            before: None,
        },
    )
    .unwrap();
    let Some(ControlResult::Timeline { day }) = manager_day.result else {
        panic!("missing timeline");
    };
    assert!(!day.entries.iter().any(|entry| matches!(
        entry.kind,
        uniterm_core::timeline::TimelineKind::Note | uniterm_core::timeline::TimelineKind::Prompt
    )));
    assert_eq!(day.times.len(), day.entries.len());
    for command in [
        ControlCommand::TimelineNote {
            project: uniterm_core::ProjectId(1),
            pane: None,
            text: "forbidden".into(),
        },
        ControlCommand::PaneRead {
            pane: uniterm_core::PaneId(1),
            lines: 10,
        },
        ControlCommand::TimelineResume { sequence: 1 },
    ] {
        let response = uniterm_client::control_request(&manager_socket, command).unwrap();
        assert_eq!(response.error.unwrap().code, "read_only");
    }
    use std::io::BufRead;
    let mut manager = UnixStream::connect(manager_socket.with_extension("control.sock")).unwrap();
    manager
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    writeln!(
        manager,
        "{}",
        serde_json::to_string(&ControlRequest {
            version: uniterm_proto::CONTROL_API_VERSION,
            id: 1,
            workspace: workspace.clone(),
            command: ControlCommand::Subscribe { after_sequence: 0 }
        })
        .unwrap()
    )
    .unwrap();
    let mut manager = std::io::BufReader::new(manager);
    let mut line = String::new();
    manager.read_line(&mut line).unwrap();
    let ControlFrame::Response(response) = serde_json::from_str(&line).unwrap() else {
        panic!("missing response");
    };
    let Some(ControlResult::Subscribed {
        current_sequence, ..
    }) = response.result
    else {
        panic!("missing subscription");
    };
    let mut previous = 0;
    while previous < current_sequence {
        line.clear();
        manager.read_line(&mut line).unwrap();
        assert!(!line.contains("Remember the second task") && !line.contains("Next: inspect"));
        let ControlFrame::Event(event) = serde_json::from_str(&line).unwrap() else {
            panic!("missing event: {line}");
        };
        assert_eq!(event.sequence, previous + 1);
        previous = event.sequence;
    }
    drop(manager);
    let stale = uniterm_client::control_request(
        &socket,
        ControlCommand::TimelineFocus {
            pane: uniterm_core::PaneId(1),
            invocation: u64::MAX,
        },
    )
    .unwrap();
    assert!(matches!(
        stale.result,
        Some(ControlResult::Mutation {
            accepted: false,
            ..
        })
    ));

    use std::os::unix::fs::PermissionsExt;
    let provider = runtime.join("fake-manager");
    let capture = runtime.join("manager-endpoint");
    std::fs::write(
        &provider,
        format!(
            "#!/bin/sh\nprintf '%s' \"$UNITERM_SOCKET\" > {temporary}\nmv {temporary} {capture}\nexec /bin/cat\n",
            temporary = uniterm_server::workflow::shell_quote(&capture.with_extension("tmp").to_string_lossy()),
            capture = uniterm_server::workflow::shell_quote(&capture.to_string_lossy())
        ),
    )
    .unwrap();
    std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();
    run(&[
        "today",
        "manager",
        provider.to_str().unwrap(),
        "1",
        "--background",
    ]);
    let deadline = Instant::now() + Duration::from_secs(5);
    // Publish the capture by rename: existence now means the child finished
    // writing it, including on macOS where open and write can be observed apart.
    while !capture.exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        std::fs::read_to_string(&capture).unwrap(),
        manager_socket.to_string_lossy()
    );
    client.send(ClientMessage::PaneList);
    client.until(|message, screen| {
        matches!(message, ServerMessage::Panes { .. }) && screen.dump_text().contains("TODAY")
    });

    // Input while browsing cannot reach the remembered shell.
    client.send(ClientMessage::Input(b"q".to_vec()));
    client.send(ClientMessage::KillServer);
    server.join().unwrap();
    let server = start();
    let deadline = Instant::now() + Duration::from_secs(5);
    // `ut today list` speaks the control API, whose socket the agent runtime
    // binds after the attach socket appears.
    while !socket.exists() || !socket.with_extension("control.sock").exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let recovered: serde_json::Value =
        serde_json::from_slice(&run(&["today", "list", "--json"])).unwrap();
    assert!(recovered["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["sequence"] == note_sequence && e["summary"] == "Remember the second task"));
    let mut stream = UnixStream::connect(&socket).unwrap();
    stream
        .write_all(&encode_frame(&ClientMessage::KillServer))
        .unwrap();
    server.join().unwrap();
}

#[test]
fn manager_activity_read_handles_busy_admission_and_a_slow_page_in_one_cli_call() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    use uniterm_proto::{
        ControlCommand, ControlFrame, ControlRequest, ControlResponse, ControlResult,
    };

    let state = common::isolate_state();
    let root = common::temp_dir("ow-read");
    let name = common::unique_workspace_name();
    let manager = root.join("manager");
    std::fs::create_dir(&manager).unwrap();
    let socket = manager.join(format!("{name}.sock"));
    let listener = UnixListener::bind(socket.with_extension("control.sock")).unwrap();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        for attempt in 1..=2 {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: ControlRequest = serde_json::from_str(&line).unwrap();
            assert_eq!(request.workspace, name);
            assert_eq!(request.id, attempt);
            assert!(matches!(
                request.command,
                ControlCommand::TimelineQuery {
                    before: Some(17),
                    ..
                }
            ));
            let reply = if attempt == 1 {
                ControlResponse::error(request.id, "server_busy", "not accepted")
            } else {
                // A cold day index can take longer than the ordinary 5s RPC.
                // A slow accepted read must not submit another index query.
                std::thread::sleep(Duration::from_secs(6));
                ControlResponse::ok(
                    request.id,
                    ControlResult::Timeline {
                        day: Box::new(uniterm_core::timeline::TimelineDay {
                            current_sequence: 42,
                            next_before: Some(9),
                            ..Default::default()
                        }),
                    },
                )
            };
            writeln!(
                reader.get_mut(),
                "{}",
                serde_json::to_string(&ControlFrame::Response(reply)).unwrap()
            )
            .unwrap();
        }
        let mut extra = String::new();
        assert_eq!(reader.read_line(&mut extra).unwrap(), 0);
    });
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ut"))
        .args(["today", "list", "--before", "17", "--json"])
        .env("UNITERM_SOCKET", socket)
        .env("XDG_RUNTIME_DIR", &root)
        .env("XDG_STATE_HOME", &state)
        .env("XDG_CONFIG_HOME", &root)
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let day: uniterm_core::timeline::TimelineDay = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!((day.current_sequence, day.next_before), (42, Some(9)));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_persistently_busy_read_stops_and_a_busy_mutation_is_never_replayed() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    use uniterm_proto::{ControlCommand, ControlFrame, ControlRequest, ControlResponse};

    common::isolate_state();
    let root = common::temp_dir("ow-busy");
    let socket = root.join(format!("{}.sock", common::unique_workspace_name()));
    let listener = UnixListener::bind(socket.with_extension("control.sock")).unwrap();
    let server = std::thread::spawn(move || {
        for attempts in [2, 1] {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            for _ in 0..attempts {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let request: ControlRequest = serde_json::from_str(&line).unwrap();
                let reply = ControlResponse::error(request.id, "server_busy", "not accepted");
                writeln!(
                    reader.get_mut(),
                    "{}",
                    serde_json::to_string(&ControlFrame::Response(reply)).unwrap()
                )
                .unwrap();
            }
            assert_eq!(reader.read_line(&mut String::new()).unwrap(), 0);
        }
    });
    for command in [
        ControlCommand::AgentList,
        ControlCommand::TimelineNote {
            project: uniterm_core::ProjectId(1),
            pane: None,
            text: "once".into(),
        },
    ] {
        let reply = uniterm_client::control_request(&socket, command).unwrap();
        assert_eq!(reply.error.unwrap().code, "server_busy");
    }
    server.join().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

/// Measures the shared terminal entry points with an unopened index and a dense
/// recorded day. An alternate binary allows a paired comparison on the same host.
#[test]
#[ignore = "large recorded day, run explicitly in release mode"]
fn dense_day_first_content_and_tab_latency() {
    use std::io::BufWriter;
    use uniterm_server::eventlog::{EventEnvelope, LogEvent, EVENT_VERSION};
    let state = common::isolate_state();
    let runtime = common::socket_root().join(format!("today-speed-{}", std::process::id()));
    std::fs::create_dir_all(&runtime).unwrap();
    std::env::set_var("XDG_RUNTIME_DIR", &runtime);
    let name = common::unique_workspace_name();
    let path = uniterm_server::persist::snapshot_path(&name).with_extension("log");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut out = BufWriter::new(std::fs::File::create(path).unwrap());
    let timestamp_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    // The opt-in stress fixture also runs on an unoptimized test server. Keep
    // its long startup/index waits separate from the first-visible-row check.
    let indexing_timeout = Duration::from_secs(if cfg!(debug_assertions) { 300 } else { 90 });
    let records = std::env::var("UNITERM_TODAY_BENCH_RECORDS")
        .map(|s| s.parse::<u64>().unwrap())
        .unwrap_or(80_000);
    eprintln!("recorded day fixture: {records} records, 320 by 82 terminal cells");
    for sequence in 1..=records {
        let event = if sequence == 1 {
            LogEvent::RunGraph {
                change: uniterm_core::run_graph::RunGraphEvent::Created {
                    run: uniterm_core::RunId(1),
                    parent: None,
                    project: uniterm_core::ProjectId(1),
                    kind: uniterm_core::run_graph::RunKind::Workflow,
                    task_id: 1,
                    title: "Dense fixture run".into(),
                },
            }
        } else {
            match sequence % 8 {
                0 => LogEvent::AgentBound {
                    pane: sequence % 7 + 1,
                    agent: "codex".into(),
                    invocation: None,
                },
                1..=4 => LogEvent::TimelineNote {
                    context: uniterm_core::timeline::TimelineContext {
                        project: Some(uniterm_core::ProjectId(1)),
                        project_name: "Bench project".into(),
                        ..Default::default()
                    },
                    text: "Dense history fixture".into(),
                },
                _ => LogEvent::TaskLaunched { relay: false },
            }
        };
        serde_json::to_writer(
            &mut out,
            &EventEnvelope {
                version: EVENT_VERSION,
                sequence,
                workspace: name.clone(),
                timestamp_ms,
                event,
            },
        )
        .unwrap();
        writeln!(out).unwrap();
    }
    drop(out);
    let binary = std::env::var_os("UNITERM_TODAY_BENCH_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_ut").into());
    let config = runtime.join("config");
    std::fs::create_dir_all(config.join("uniterm")).unwrap();
    std::fs::write(config.join("uniterm/uniterm.conf"), "run-graph = on\n").unwrap();
    let startup = Instant::now();
    let mut child = std::process::Command::new(binary)
        .args(["serve", &name])
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_STATE_HOME", &state)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env_remove("UNITERM_SOCKET")
        .env_remove("UNITERM_PANE_ID")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    struct Kill<'a>(&'a mut std::process::Child);
    impl Drop for Kill<'_> {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _guard = Kill(&mut child);
    let path = uniterm_server::server::default_socket_path(&name);
    let deadline = Instant::now() + Duration::from_secs(60);
    let stream = loop {
        if let Ok(s) = UnixStream::connect(&path) {
            break s;
        }
        assert!(Instant::now() < deadline, "server startup");
        std::thread::sleep(Duration::from_millis(10));
    };
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut client = Client {
        stream,
        decoder: FrameDecoder::new(),
        screen: Terminal::new(320, 82),
    };
    client.send(ClientMessage::Attach {
        term: "xterm-256color".into(),
        cols: 320,
        rows: 82,
    });
    client.until_with_timeout(indexing_timeout, |_, screen| {
        screen.dump_text().contains("PROJECTS")
    });
    eprintln!("server startup and terminal attach {:?}", startup.elapsed());
    let start = Instant::now();
    client.send(ClientMessage::Command(uniterm_proto::Command::Today));
    client.until(|_, screen| {
        let s = screen.dump_text();
        s.contains("Workspace now") || s.contains("Dense history fixture")
    });
    eprintln!("cold first workspace content {:?}", start.elapsed());
    if !client.screen.dump_text().contains("Dense history fixture") {
        client.until(|_, screen| screen.dump_text().contains("Dense history fixture"));
    }
    eprintln!("cold first recorded observation {:?}", start.elapsed());
    if !client.screen.dump_text().contains("128 observations") {
        client.until_with_timeout(indexing_timeout, |_, screen| {
            screen.dump_text().contains("128 observations")
        });
    }
    eprintln!("cold indexed page {:?}", start.elapsed());
    for (key, label) in [
        (b'2', "Agent flow"),
        (b'3', "RUN GRAPH"),
        (b'n', "AGENT / PANE"),
        // Returning from Runs already selected Timeline. A repeated
        // selection emits no frame, so measure a real round trip.
        (b'2', "Agent flow"),
        (b'1', "Dense history fixture"),
    ] {
        let start = Instant::now();
        client.send(ClientMessage::Input(vec![key]));
        client.until(|_, screen| {
            let text = screen.dump_text();
            text.contains(label)
                && match label {
                    "AGENT / PANE" | "Agent flow" => text.to_lowercase().contains("codex"),
                    "RUN GRAPH" => text.contains("Dense fixture run"),
                    _ => true,
                }
        });
        eprintln!("switch {label} {:?}", start.elapsed());
    }
    client.send(ClientMessage::Input(vec![27]));
    client.until(|_, screen| !screen.dump_text().contains("1 Timeline"));
    let start = Instant::now();
    client.send(ClientMessage::Command(uniterm_proto::Command::Today));
    client.until(|_, screen| screen.dump_text().contains("Dense history fixture"));
    eprintln!("reopen recorded observation {:?}", start.elapsed());
    client.send(ClientMessage::KillServer);
    assert!(_guard.0.wait().unwrap().success());
}
