//! A cold-start client can type into the saved Tab and switch Projects while
//! the rest of a crash-saved Workspace is coming online.

use std::collections::BTreeSet;
use std::io::Write;
use std::os::unix::{fs::PermissionsExt, net::UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use uniterm_core::{Cell, Grid, LayoutNode, PaneId, ProjectId, SplitDir};
use uniterm_proto::{encode_frame, ClientMessage};
use uniterm_server::persist::{self, AgentLaunchSnap, PaneSnap, ProjectSnap, Snapshot, WinSnap};

mod common;

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn server_command(name: &str, state: &Path, runtime: &Path, config: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ut"));
    command
        .args(["serve", name])
        .env("XDG_STATE_HOME", state)
        .env("XDG_RUNTIME_DIR", runtime)
        .env("XDG_CONFIG_HOME", config)
        .stdout(Stdio::null());
    command
}

fn executable(path: &Path, script: &str) {
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn wait_for(mut ready: impl FnMut() -> bool, message: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(Instant::now() < deadline, "{message}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn crash_restore_prioritizes_input_and_preserves_background_shells_and_native_sessions() {
    const PROJECTS: u64 = 6;
    const PANES: u64 = 8;
    let state = common::isolate_state();
    let name = common::unique_workspace_name();
    let runtime = common::socket_root().join(&name);
    std::fs::create_dir_all(&runtime).unwrap();
    let fixture = state.join(&name);
    std::fs::create_dir_all(&fixture).unwrap();
    let fixture = fixture.canonicalize().unwrap();
    let shell = fixture.join("shell");
    let agent = fixture.join("codex");
    // Native profiles use the ordinary shell -c path. Both stand-ins consume
    // real PTY input and report their invocation so duplicates are observable.
    executable(
        &shell,
        r#"#!/bin/sh
if [ "$1" = "-c" ]; then exec /bin/sh "$@"; fi
case "$PWD" in "$FIXTURE"/project-*) printf 'shell %s %s\n' "$UNITERM_PANE_ID" "$PWD" >> "$FIXTURE/starts";; esac
while IFS= read -r line; do printf '%s %s\n' "$UNITERM_PANE_ID" "$line" >> "$FIXTURE/input"; done
"#,
    );
    executable(
        &agent,
        r#"#!/bin/sh
printf 'agent %s %s %s\n' "$UNITERM_PANE_ID" "$PWD" "$*" >> "$FIXTURE/starts"
while IFS= read -r line; do :; done
"#,
    );
    let mut projects = Vec::new();
    let mut windows = Vec::new();
    let mut expected = BTreeSet::new();
    let mut grid = Grid::new(30, 1);
    for (x, ch) in "saved scrollback".chars().enumerate() {
        grid.set_scalar(x as u16, 0, ch, Cell::default(), 1);
    }
    for p in 1..=PROJECTS {
        let root = fixture.join(format!("project-{p}"));
        std::fs::create_dir(&root).unwrap();
        let root = root.to_str().unwrap();
        projects.push(ProjectSnap {
            id: ProjectId(p),
            name: format!("Project {p}"),
            root: root.into(),
            active_pane: Some(PaneId(p * PANES)),
            metadata: vec![],
        });
        for t in 1..=PANES {
            let id = (p - 1) * PANES + t;
            let session = format!("session-{id}");
            let agent_launch = if t == 1 {
                expected.insert(format!("agent {id} {root} resume {session}"));
                Some(AgentLaunchSnap {
                    provider: "codex".into(),
                    session_id: Some(session.clone()),
                    resume_command: vec!["codex".into(), "resume".into(), session],
                })
            } else {
                expected.insert(format!("shell {id} {root}"));
                None
            };
            let pane = PaneSnap {
                id: PaneId(id),
                cwd: None,
                content: grid.export_lines(1),
                metadata: vec![],
                launch_args: vec![],
                agent_launch,
            };
            if t == PANES {
                // The selected Pane is the second leaf of a late split Tab.
                let tab: &mut WinSnap = windows.last_mut().unwrap();
                tab.layout.split(tab.active, SplitDir::Horizontal, pane.id);
                tab.active = pane.id;
                tab.panes.push(pane);
            } else {
                windows.push(WinSnap {
                    stack_expanded: false,
                    stack_parent: None,
                    layout_mode: Default::default(),
                    project: ProjectId(p),
                    layout: LayoutNode::Leaf(pane.id),
                    active: pane.id,
                    zoomed: None,
                    name: Some(format!("Tab {t}")),
                    panes: vec![pane],
                });
            }
        }
    }
    let count = PROJECTS * PANES;
    let snapshot = Snapshot::new(
        windows.len() - 1,
        count + 1,
        ProjectId(PROJECTS),
        PROJECTS + 1,
        projects,
        windows,
    );
    persist::save(&name, &snapshot).unwrap();
    let mut server = Server(
        server_command(&name, &state, &runtime, &fixture.join("config"))
            .env(
                "PATH",
                std::env::join_paths([fixture.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                    .unwrap(),
            )
            .env("SHELL", &shell)
            .env("FIXTURE", &fixture)
            .spawn()
            .unwrap(),
    );
    let socket = runtime.join("uniterm").join(format!("{name}.sock"));
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut client = loop {
        if let Ok(stream) = UnixStream::connect(&socket) {
            break stream;
        }
        assert!(
            Instant::now() < deadline && server.0.try_wait().unwrap().is_none(),
            "server did not accept connections"
        );
        std::thread::sleep(Duration::from_millis(2));
    };
    let mut input = encode_frame(&ClientMessage::Attach {
        term: "xterm".into(),
        cols: 100,
        rows: 30,
    });
    input.extend(encode_frame(&ClientMessage::Input(
        b"first-input\r".to_vec(),
    )));
    client.write_all(&input).unwrap();
    let read = |file: &str| std::fs::read_to_string(fixture.join(file)).unwrap_or_default();
    wait_for(
        || {
            read("input")
                .lines()
                .any(|line| line == format!("{count} first-input"))
        },
        "the first attached keystrokes did not reach the saved active Pane",
    );
    let listing = uniterm_client::pane_list(&socket).unwrap().1;
    assert_eq!(listing.len(), count as usize);
    assert_eq!(listing.iter().find(|p| p.active).unwrap().id, PaneId(count));
    let background = PaneId((PROJECTS / 2) * PANES - 1);
    assert_eq!(
        uniterm_client::pane_send(&socket, background, b"background-input\r".to_vec()).unwrap(),
        Some(true)
    );
    wait_for(
        || {
            read("input")
                .lines()
                .any(|line| line == format!("{} background-input", background.0))
        },
        "accepted input went missing in a background Pane",
    );
    assert_eq!(
        uniterm_client::pane_list(&socket)
            .unwrap()
            .1
            .iter()
            .find(|p| p.active)
            .unwrap()
            .id,
        PaneId(count),
    );
    let target = PaneId((PROJECTS - 1) * PANES);
    assert!(uniterm_client::pane_focus(&socket, target).unwrap());
    assert_eq!(
        uniterm_client::pane_send(&socket, target, b"after-switch\r".to_vec()).unwrap(),
        Some(true)
    );
    wait_for(
        || {
            read("input")
                .lines()
                .any(|line| line == format!("{} after-switch", target.0))
        },
        "input was lost when switching Projects",
    );
    wait_for(
        || read("starts").lines().count() >= count as usize,
        "background shells or native agents did not start",
    );
    let starts = read("starts");
    let actual: BTreeSet<_> = starts.lines().map(str::to_owned).collect();
    assert_eq!(
        actual, expected,
        "wrong shell cwd, agent argv or Pane identity"
    );
    assert_eq!(starts.lines().count(), actual.len(), "duplicate launches");
    let active_start = starts
        .lines()
        .position(|line| line.starts_with(&format!("shell {count} ")))
        .unwrap();
    assert!(
        active_start < count as usize / 2,
        "the last Project's selected shell waited behind {active_start} other launches"
    );
    let history = uniterm_client::pane_read(&socket, PaneId(1), 100)
        .unwrap()
        .unwrap()
        .0;
    assert!(history.contains("saved scrollback"), "{history:?}");
    uniterm_client::kill_server(&socket).unwrap();
    assert!(server.0.wait().unwrap().success());
    std::fs::remove_dir_all(runtime).unwrap();
}

#[test]
fn clean_catalog_with_264_named_tabs_accepts_a_client_and_can_stop_during_restore() {
    use uniterm_proto::{WorkspaceDefinition, WorkspaceProjectDefinition, WorkspaceTabDefinition};
    use uniterm_server::workspace_catalog;

    let state = common::isolate_state();
    let name = common::unique_workspace_name();
    let runtime = common::socket_root().join(&name);
    std::fs::create_dir_all(&runtime).unwrap();
    let projects = (1..=12)
        .map(|id| WorkspaceProjectDefinition {
            id: ProjectId(id),
            name: format!("Project {id}"),
            root: runtime.to_str().unwrap().into(),
            worktree: None,
            active_tab: 21,
            tabs: (1..=22)
                .map(|tab| WorkspaceTabDefinition {
                    stack_expanded: false,
                    parent_tab: None,
                    layout_mode: Default::default(),
                    name: Some(format!("Tab {tab}")),
                    layout: Default::default(),
                })
                .collect(),
        })
        .collect();
    let definition = WorkspaceDefinition {
        version: WorkspaceDefinition::VERSION,
        active_project: ProjectId(12),
        agent_scope_workspace: false,
        server_scope_workspace: false,
        file_sort: Default::default(),
        projects,
    };
    workspace_catalog::append_line(&name, &workspace_catalog::encode(&definition).unwrap())
        .unwrap();
    let mut server = Server(
        server_command(&name, &state, &runtime, &state.join(&name))
            .env("SHELL", "/bin/sh")
            .spawn()
            .unwrap(),
    );
    let socket = runtime.join("uniterm").join(format!("{name}.sock"));
    common::wait_for_socket(&socket);
    let (_, panes) = uniterm_client::pane_list(&socket).unwrap();
    assert_eq!(panes.len(), 264);
    let active = panes.iter().find(|pane| pane.active).unwrap();
    assert_eq!((active.project, active.tab), (ProjectId(12), 22));
    uniterm_client::kill_server(&socket).unwrap();
    assert!(server.0.wait().unwrap().success());
    assert_eq!(workspace_catalog::load(&name).unwrap(), definition);
    assert!(!persist::snapshot_path(&name).exists());
    std::fs::remove_dir_all(runtime).unwrap();
}
