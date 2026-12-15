//! Offline recovery evidence must never expose terminal content or imply liveness.
#![cfg(unix)]
mod common;
use serde_json::{json, Value};
use std::process::Command;
use uniterm_core::{LayoutNode, PaneId, ProjectId};
use uniterm_server::{eventlog, persist};

fn incident_hierarchy() -> persist::Snapshot {
    let pane = PaneId(37);
    let project = ProjectId(4);
    let mut snapshot = persist::Snapshot::new_with_sequence(
        0,
        38,
        project,
        5,
        vec![persist::ProjectSnap {
            id: project,
            name: "Tools".into(),
            root: "/tmp/tools".into(),
            active_pane: Some(pane),
            metadata: vec![],
        }],
        vec![persist::WinSnap {
            stack_expanded: false,
            stack_parent: None,
            layout_mode: Default::default(),
            project,
            layout: LayoutNode::Leaf(pane),
            active: pane,
            zoomed: None,
            name: Some("long-running".into()),
            panes: vec![persist::PaneSnap {
                id: pane,
                cwd: None,
                content: vec![],
                metadata: vec![],
                launch_args: vec!["private-command".into()],
                agent_launch: None,
            }],
        }],
        10,
    );
    // Match the reported hierarchy size without opening a single incident PTY.
    for n in 1..28 {
        let mut extra = snapshot.projects[0].clone();
        extra.id = ProjectId(project.0 + n);
        extra.name = format!("Project {n}");
        extra.active_pane = None;
        snapshot.projects.push(extra);
    }
    let mut next = pane.0 + 1;
    for n in 1..229 {
        let mut window = snapshot.windows[0].clone();
        window.project = snapshot.projects[n % 28].id;
        window.name = Some(format!("Tab {n}"));
        window.active = PaneId(next);
        window.layout = LayoutNode::Leaf(PaneId(next));
        window.panes[0].id = PaneId(next);
        next += 1;
        if n <= 57 {
            let mut extra = window.panes[0].clone();
            extra.id = PaneId(next);
            window.layout = LayoutNode::Split {
                dir: uniterm_core::SplitDir::Vertical,
                ratio: 0.5,
                first: Box::new(window.layout),
                second: Box::new(LayoutNode::Leaf(extra.id)),
            };
            window.panes.push(extra);
            next += 1;
        }
        snapshot.windows.push(window);
    }
    snapshot.next_pane_id = next;
    snapshot.next_project_id = project.0 + 28;
    snapshot
}

#[test]
fn doctor_inventory_replays_newer_agent_identity_without_starting_the_workspace() {
    let state = common::isolate_state();
    let runtime = common::temp_dir("doctor");
    let name = common::unique_workspace_name();
    let pane = PaneId(37);
    let snapshot = incident_hierarchy();
    persist::save(&name, &snapshot).unwrap();
    let append = |sequence, timestamp_ms, event| {
        let envelope = eventlog::EventEnvelope {
            version: 1,
            sequence,
            timestamp_ms,
            workspace: name.clone(),
            event,
        };
        eventlog::append_line(
            &name,
            &format!("{}\n", serde_json::to_string(&envelope).unwrap()),
        )
        .unwrap();
    };
    append(9, 27, eventlog::LogEvent::PaneSpawned { pane: 38 });
    append(
        10,
        30,
        eventlog::LogEvent::TimelineBoundary {
            reason: "Workspace started".into(),
        },
    );
    append(
        11,
        42,
        eventlog::LogEvent::AgentBound {
            pane: pane.0,
            agent: "fixture-agent".into(),
            invocation: None,
        },
    );
    append(
        12,
        43,
        eventlog::LogEvent::AgentStatus {
            pane: pane.0,
            status: uniterm_core::AgentStatus::Working,
        },
    );
    let snapshot_path = persist::snapshot_path(&name);
    let journal_path = snapshot_path.with_extension("log");
    use std::io::Write as _;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&journal_path)
        .unwrap()
        .write_all(b"{\"version\":")
        .unwrap();
    let before = (
        std::fs::read(&snapshot_path).unwrap(),
        std::fs::read(&journal_path).unwrap(),
    );
    let out = Command::new(env!("CARGO_BIN_EXE_ut"))
        .args(["doctor", "inventory", "--json", "--oldest", "-w", &name])
        .env("XDG_STATE_HOME", &state)
        .env_remove("UNITERM_SOCKET")
        .env_remove("UNITERM_INBOX_IDENTITY")
        .env("XDG_RUNTIME_DIR", &runtime)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["source"], "journal");
    assert!(report["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w.as_str().unwrap().contains("incomplete record")));
    assert_eq!(report["structural_sequence"], 11);
    assert!(report["panes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["last_terminal_input"].is_null()));
    assert_eq!(report["project_count"], 28);
    assert_eq!(report["tab_count"], 229);
    assert_eq!(report["panes"].as_array().unwrap().len(), 286);
    assert_eq!(report["panes"][0]["pane_id"], 38);
    assert_eq!(
        report["panes"][0]["last_recorded_activity"]["before_latest_start"],
        true
    );
    assert!(report["panes"][2]["last_recorded_activity"].is_null());
    let row = &report["panes"][1];
    assert_eq!(row["pane_id"], 37);
    assert_eq!(row["agent"], "fixture-agent");
    assert_eq!(row["project"], "Tools");
    assert_eq!(row["tab_name"], "long-running");
    assert!(row["status"].is_null());
    assert_eq!(
        row["last_recorded_activity"],
        json!({"event":"agent_status","sequence":12,"timestamp_ms":43,"status":"working"})
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("private-command"));
    assert_eq!(
        before,
        (
            std::fs::read(snapshot_path).unwrap(),
            std::fs::read(journal_path).unwrap()
        )
    );
    for scope in ["manager", "inbox"] {
        let output = Command::new(env!("CARGO_BIN_EXE_ut"))
            .args(["doctor", "inventory", "-w", &name, "--json"])
            .env("XDG_STATE_HOME", &state)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("UNITERM_SOCKET", runtime.join(scope).join("other.sock"))
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
    assert!(!runtime
        .join("uniterm")
        .join(format!("{name}.sock"))
        .exists());
}

#[test]
fn live_inventory_reports_stable_ids_for_targeted_close() {
    let state = common::isolate_state();
    let runtime = common::temp_dir("doctor-live");
    let name = common::unique_workspace_name();
    let ut = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ut"));
        command
            .args(args)
            .env("XDG_STATE_HOME", &state)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env_remove("UNITERM_INBOX_IDENTITY")
            .env_remove("UNITERM_SOCKET");
        command
    };
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _server = Child(ut(&["serve", &name]).spawn().unwrap());
    let path = runtime.join("uniterm").join(format!("{name}.control.sock"));
    common::wait_for_socket(&path);
    let run = |args: &[&str]| {
        let out = ut(args).args(["-w", &name]).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    let inventory =
        || serde_json::from_slice::<Value>(&run(&["doctor", "inventory", "--json"])).unwrap();
    let first = inventory();
    assert_eq!(first["source"], "live");
    assert_eq!(first["panes"][0]["focused"], true);
    let original = first["panes"][0]["pane_id"].as_u64().unwrap();
    let private_state = common::temp_dir("claim-only");
    let locks = private_state.join("uniterm/locks");
    std::fs::create_dir_all(&locks).unwrap();
    std::fs::hard_link(
        persist::lock_path(&name),
        locks.join(format!("{name}.lock")),
    )
    .unwrap();
    let off = ut(&["doctor", "inventory", "--offline", "--json", "-w", &name])
        .env("XDG_STATE_HOME", &private_state)
        .output()
        .unwrap();
    assert!(
        off.status.success(),
        "{}",
        String::from_utf8_lossy(&off.stderr)
    );
    let off: Value = serde_json::from_slice(&off.stdout).unwrap();
    assert_eq!(off["source"], "kernel");
    let observed = &off["panes"][0];
    assert_eq!(observed["pane_id"], original);
    assert_eq!(observed["process"]["server_pid"], _server.0.id());
    assert!(observed["process"]["session_leader_pid"].as_u64().unwrap() > 1);
    assert!(observed["process"]["observed_at_ms"].as_u64().unwrap() > 0);
    assert!(observed["project_id"].is_null());
    run(&["pane", "split", &original.to_string(), "--background"]);
    let second = inventory();
    let panes = second["panes"].as_array().unwrap();
    assert_eq!(panes.len(), 2);
    let split = panes
        .iter()
        .filter_map(|p| p["pane_id"].as_u64())
        .find(|id| *id != original)
        .unwrap();
    run(&[
        "pane",
        "metadata",
        &split.to_string(),
        "uniterm.input_minute",
        "999",
    ]);
    run(&[
        "pane",
        "send-keys",
        &original.to_string(),
        "private-input-marker",
    ]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let (observed, saved) = loop {
        let current = inventory();
        let offline: Value =
            serde_json::from_slice(&run(&["doctor", "inventory", "--json", "--offline"])).unwrap();
        let input = |report: &Value, pane: u64| {
            report["panes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["pane_id"] == pane)
                .unwrap()["last_terminal_input"]
                .clone()
        };
        assert!(
            input(&current, split).is_null(),
            "ordinary public metadata cannot fabricate an input observation"
        );
        let observed = input(&current, original);
        let saved = input(&offline, original);
        if !observed.is_null() && !saved.is_null() {
            break (observed, saved);
        }
        assert!(
            std::time::Instant::now() < deadline,
            "missing live or saved input observation"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert_eq!(observed, saved);
    let minute = observed["minute_start_unix_ms"].as_u64().unwrap();
    assert!(minute > 0 && minute % 60_000 == 0);
    assert!(
        !std::fs::read_to_string(persist::snapshot_path(&name).with_extension("log"))
            .unwrap()
            .contains("private-input-marker")
    );
    for args in [
        vec!["doctor".into(), "close".into(), split.to_string()],
        vec![
            "doctor".into(),
            "close".into(),
            split.to_string(),
            split.to_string(),
            "--confirm".into(),
        ],
        vec![
            "doctor".into(),
            "close".into(),
            split.to_string(),
            "99999".into(),
            "--confirm".into(),
        ],
        vec![
            "doctor".into(),
            "close".into(),
            split.to_string(),
            original.to_string(),
            "--confirm".into(),
        ],
    ] {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        assert!(!ut(&args)
            .args(["-w", &name])
            .output()
            .unwrap()
            .status
            .success());
    }
    assert_eq!(inventory()["panes"].as_array().unwrap().len(), 2);
    let result: Value = serde_json::from_slice(&run(&[
        "doctor",
        "close",
        &split.to_string(),
        "--confirm",
        "--json",
    ]))
    .unwrap();
    assert_eq!(result["closed"], json!([split]));
    assert!(result["unknown"].is_null());
    let final_report = inventory();
    assert_eq!(final_report["panes"].as_array().unwrap().len(), 1);
    assert_eq!(final_report["panes"][0]["pane_id"], original);
    assert!(ut(&["kill", &name]).status().unwrap().success());
}

fn capabilities(doctor: bool) -> uniterm_proto::ControlResult {
    uniterm_proto::ControlResult::Capabilities {
        protocol_version: uniterm_proto::CONTROL_API_VERSION,
        server_build: None,
        capabilities: if doctor {
            vec!["workspace.doctor".into(), "workspace.doctor_close".into()]
        } else {
            vec![]
        },
        max_frame_bytes: uniterm_proto::CONTROL_MAX_FRAME_BYTES,
        max_connections: 16,
        max_queued_frames: 16,
        max_queued_requests: 16,
    }
}

#[test]
fn doctor_close_keeps_one_connection_and_never_retries_an_unacknowledged_pane() {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixListener;
    use uniterm_proto::{
        ControlCommand, ControlFrame, ControlRequest, ControlResponse, ControlResult, PaneInfo,
    };
    let state = common::isolate_state();
    let runtime = common::temp_dir("one-close");
    let name = common::unique_workspace_name();
    let dir = runtime.join("uniterm");
    std::fs::create_dir(&dir).unwrap();
    let listener = UnixListener::bind(dir.join(format!("{name}.control.sock"))).unwrap();
    let owner = name.clone();
    let worker = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        // Removing the listener emulates exactly one accepted operator slot.
        drop(listener);
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut present = vec![1, 2, 3, 4];
        for expected in ["capabilities", "list", "close", "list", "close"] {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: ControlRequest = serde_json::from_str(&line).unwrap();
            assert_eq!(request.workspace, owner);
            let result = match request.command {
                ControlCommand::Capabilities if expected == "capabilities" => capabilities(true),
                ControlCommand::PaneList if expected == "list" => ControlResult::Panes {
                    workspace: owner.clone(),
                    panes: present
                        .iter()
                        .map(|&id| PaneInfo {
                            id: PaneId(id),
                            project: ProjectId(1),
                            project_name: "Project".into(),
                            tab: 1,
                            tab_name: "Tab 1".into(),
                            pane: id as u32,
                            active: id == 1,
                            stack_parent: None,
                            layout_mode: Default::default(),
                        })
                        .collect(),
                },
                ControlCommand::DoctorClose {
                    pane: PaneId(id),
                    confirmed: true,
                } if expected == "close" => {
                    if id == 3 {
                        return;
                    }
                    assert_eq!(id, 2);
                    present.retain(|&pane| pane != id);
                    ControlResult::Mutation {
                        resource: "pane".into(),
                        id: Some(id),
                        found: true,
                        accepted: true,
                    }
                }
                other => panic!("unexpected {other:?}"),
            };
            writeln!(
                reader.get_mut(),
                "{}",
                serde_json::to_string(&ControlFrame::Response(ControlResponse::ok(
                    request.id, result
                )))
                .unwrap()
            )
            .unwrap();
        }
    });
    let out = Command::new(env!("CARGO_BIN_EXE_ut"))
        .args([
            "doctor",
            "close",
            "2",
            "3",
            "4",
            "--confirm",
            "--json",
            "-w",
            &name,
        ])
        .env("XDG_STATE_HOME", state)
        .env("XDG_RUNTIME_DIR", runtime)
        .env_remove("UNITERM_SOCKET")
        .env_remove("UNITERM_INBOX_IDENTITY")
        .output()
        .unwrap();
    worker.join().unwrap();
    assert!(!out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["closed"], json!([2]));
    assert_eq!(report["unknown"], 3);
    assert_eq!(report["remaining"], json!([4]));
}

#[test]
fn legacy_one_slot_refuses_before_sending_any_close() {
    for allow in [false, true] {
        legacy_close_refused(allow);
    }
}

fn legacy_close_refused(allow: bool) {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixListener;
    use uniterm_proto::{ControlCommand, ControlFrame, ControlRequest, ControlResponse};
    let state = common::isolate_state();
    let runtime = common::temp_dir(if allow { "one-legacy" } else { "safe-legacy" });
    let name = common::unique_workspace_name();
    let dir = runtime.join("uniterm");
    std::fs::create_dir(&dir).unwrap();
    let listener = UnixListener::bind(dir.join(format!("{name}.control.sock"))).unwrap();
    let worker = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        drop(listener);
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(8)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let request: ControlRequest = serde_json::from_str(&line).unwrap();
        assert_eq!(request.command, ControlCommand::Capabilities);
        writeln!(
            reader.get_mut(),
            "{}",
            serde_json::to_string(&ControlFrame::Response(ControlResponse::ok(
                request.id,
                capabilities(false)
            )))
            .unwrap()
        )
        .unwrap();
        line.clear();
        assert_eq!(reader.read_line(&mut line).unwrap(), 0);
    });
    let out = Command::new(env!("CARGO_BIN_EXE_ut"))
        .args(["doctor", "close", "2", "--confirm", "--json", "-w", &name])
        .args(allow.then_some("--allow-legacy-close"))
        .env("XDG_STATE_HOME", state)
        .env("XDG_RUNTIME_DIR", runtime)
        .env_remove("UNITERM_SOCKET")
        .env_remove("UNITERM_INBOX_IDENTITY")
        .output()
        .unwrap();
    worker.join().unwrap();
    assert!(!out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["closed"], json!([]));
    assert_eq!(report["remaining"], json!([2]));
    assert!(report["unknown"].is_null());
    assert!(report["error"].as_str().unwrap().contains(if allow {
        "spare descriptors"
    } else {
        "--allow-legacy-close"
    }));
}

#[test]
fn protected_catalog_without_pane_ids_rejects_missing_key_and_returns_anonymous_slots() {
    let state = common::isolate_state();
    let runtime = common::temp_dir("catalog");
    let name = common::unique_workspace_name();
    let key = runtime.join("private-key");
    let definition = json!({
        "version":2, "active_project":4,
        "projects":[{"id":4,"name":"Retained catalog","root":"/private","active_tab":0,
            "tabs":[{"name":"Recovered Tab","layout":"Pane"}]}]
    });
    uniterm_server::workspace_catalog::append_line(&name, &format!("{definition}\n")).unwrap();
    uniterm_server::privacy::generate_key(&key).unwrap();
    uniterm_server::privacy::protect(&name, &key).unwrap();
    let invoke = |key: Option<&std::path::Path>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ut"));
        command
            .args(["doctor", "inventory", "--offline", "-w", &name, "--json"])
            .env("XDG_STATE_HOME", &state)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env_remove("UNITERM_INBOX_IDENTITY")
            .env_remove("UNITERM_SOCKET")
            .env_remove("UNITERM_STATE_KEY_FILE");
        if let Some(key) = key {
            command.env("UNITERM_STATE_KEY_FILE", key);
        }
        command.output().unwrap()
    };
    let locked = invoke(None);
    assert!(!locked.status.success());
    assert!(locked.stdout.is_empty());
    let unlocked = invoke(Some(&key));
    assert!(
        unlocked.status.success(),
        "{}",
        String::from_utf8_lossy(&unlocked.stderr)
    );
    let report: Value = serde_json::from_slice(&unlocked.stdout).unwrap();
    assert_eq!(report["source"], "catalog");
    assert_eq!(report["panes"], json!([]));
    assert_eq!(report["remembered_tabs"][0]["pane_slots"], 1);
    assert_eq!(report["remembered_tabs"][0]["project"], "Retained catalog");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "incident checkpoint with three million terminal cells under a 64 MiB address-space limit"]
fn plaintext_incident_inventory_fits_under_64_mib() {
    use std::os::unix::process::CommandExt as _;
    const CELLS: usize = 3_181_461;
    let state = common::isolate_state();
    let runtime = common::temp_dir("doctor-rss");
    let name = common::unique_workspace_name();
    let mut snapshot = incident_hierarchy();
    let mut sample = uniterm_core::Grid::new(1, 1);
    sample.set_scalar(0, 0, 'x', uniterm_core::Cell::default(), 1);
    let cell = sample.export_lines(1).pop().unwrap().cells.pop().unwrap();
    for (index, pane) in snapshot
        .windows
        .iter_mut()
        .flat_map(|tab| &mut tab.panes)
        .enumerate()
    {
        let count = (index + 1) * CELLS / 286 - index * CELLS / 286;
        for part in (0..count).step_by(80) {
            pane.content.push(uniterm_core::StoredLine {
                cells: vec![cell.clone(); (count - part).min(80)],
                wrapped: false,
            });
        }
    }
    persist::save(&name, &snapshot).unwrap();
    drop(snapshot);
    const LIMIT: libc::rlim_t = 64 * 1024 * 1024;
    assert!(
        std::fs::metadata(persist::snapshot_path(&name))
            .unwrap()
            .len()
            > LIMIT
    );
    let mut command = Command::new(env!("CARGO_BIN_EXE_ut"));
    command
        .args(["doctor", "inventory", "--offline", "-w", &name, "--json"])
        .env("XDG_STATE_HOME", &state)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env_remove("UNITERM_INBOX_IDENTITY")
        .env_remove("UNITERM_SOCKET");
    // SAFETY: setrlimit applies only to the disposable child before exec.
    unsafe {
        command.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: LIMIT,
                rlim_max: LIMIT,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = command.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["project_count"], 28);
    assert_eq!(report["tab_count"], 229);
    assert_eq!(report["panes"].as_array().unwrap().len(), 286);
}
