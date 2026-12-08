//! The combined Projects rail through one real terminal and two real servers:
//! explicit discovery fills it, a click switches hosts and focuses the exact
//! Project even though both hosts number theirs from one, a card that went
//! stale switches nothing, and an idle rail writes no bytes.
mod common;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use uniterm_core::machine::{MachineEvent, MachineProfile};
use uniterm_core::ProjectId;
use uniterm_proto::{ClientMessage, ControlCommand};
use uniterm_server::{pty::PtyProcess, Terminal};

const BIN: &str = env!("CARGO_BIN_EXE_ut");
const COLS: u16 = 120;
const ROWS: u16 = 34;
const RAIL: usize = 30;

struct Hosts {
    root: PathBuf,
    children: Vec<Child>,
}

impl Drop for Hosts {
    fn drop(&mut self) {
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Hosts {
    /// Each host has its own runtime, state and config root, like two machines.
    fn start(&mut self, host: &str, workspace: &str, shell: &Path, combined: bool) -> PathBuf {
        let root = self.root.join(host);
        fs::create_dir_all(root.join("uniterm")).unwrap();
        fs::write(
            root.join("uniterm/uniterm.conf"),
            format!(
                "sidebar = true\nsidebar-width = {RAIL}\ncombined-projects = {combined}\n\
                 auto-install-connectors = false\nauto-update-connectors = false\n"
            ),
        )
        .unwrap();
        let child = Command::new(BIN)
            .args(["serve", workspace])
            .env("XDG_RUNTIME_DIR", &root)
            .env("XDG_STATE_HOME", &root)
            .env("XDG_CONFIG_HOME", &root)
            .env("SHELL", shell)
            .env_remove("UNITERM_SOCKET")
            .env_remove("UNITERM_PANE_ID")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.children.push(child);
        let socket = root.join("uniterm").join(format!("{workspace}.sock"));
        common::wait_for_socket(&socket);
        socket
    }
}

struct Attach {
    pty: PtyProcess,
    screen: Terminal,
}

impl Drop for Attach {
    fn drop(&mut self) {
        let _ = self.pty.kill();
    }
}

impl Attach {
    fn pump(&mut self, wait: Duration) -> usize {
        let deadline = Instant::now() + wait;
        let mut buf = [0; 8192];
        let mut total = 0;
        loop {
            match self.pty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    self.screen.feed(&buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => panic!("terminal: {e}"),
            }
        }
        total
    }

    fn wait_screen(&mut self, expected: &str, matches: impl Fn(&str) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            self.pump(Duration::from_millis(20));
            if !self.screen.synchronized_output() && matches(&self.screen.dump_text()) {
                return;
            }
        }
        panic!("missing {expected:?}: {}", self.screen.dump_text());
    }

    fn wait_for(&mut self, text: &str) {
        self.wait_screen(text, |frame| frame.contains(text));
    }

    /// Keep consuming the real terminal while the new attachment verifies
    /// the destination and sends its focus request. A full PTY can block the
    /// client on its initial paint before the request reaches the server.
    fn wait_active(&mut self, socket: &Path, project: ProjectId) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            self.pump(Duration::from_millis(20));
            if state(socket).0 == project {
                return;
            }
        }
        panic!(
            "{} never focused {project:?}: {}",
            socket.display(),
            self.screen.dump_text()
        );
    }

    fn key(&mut self, bytes: &[u8]) {
        assert_eq!(self.pty.write_some(bytes).unwrap(), bytes.len());
    }

    fn rail(&self) -> Vec<String> {
        self.screen
            .dump_text()
            .lines()
            .map(|line| line.chars().take(RAIL - 1).collect())
            .collect()
    }

    /// Click the name row of the card whose detail row carries `host` after `name`.
    fn click_card(&mut self, name: &str, host: &str) {
        let rail = self.rail();
        let row = rail
            .windows(2)
            .position(|pair| pair[0].contains(name) && pair[1].contains(host))
            .unwrap_or_else(|| panic!("no {name:?} card on {host:?}: {rail:#?}"));
        let press = format!("\x1b[<0;6;{0}M\x1b[<0;6;{0}m", row + 1);
        self.key(press.as_bytes());
    }
}

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn state(socket: &Path) -> (ProjectId, Vec<uniterm_proto::ProjectInfo>) {
    let (_, active, projects) =
        uniterm_client::workspace_request(socket, ClientMessage::WorkspaceState).unwrap();
    (active, projects)
}

fn mutate(socket: &Path, request: ClientMessage) {
    uniterm_client::workspace_request(socket, request).unwrap();
}

/// Give both hosts Projects 1 and 2 with distinct names, leaving 2 active.
fn seed(socket: &Path, first: &str, second: &str) {
    mutate(
        socket,
        ClientMessage::ProjectRename {
            project: ProjectId(1),
            name: first.into(),
        },
    );
    mutate(
        socket,
        ClientMessage::ProjectCreate {
            name: second.into(),
            root: "/tmp".into(),
        },
    );
    let (active, projects) = state(socket);
    assert_eq!(
        projects.iter().map(|p| p.id.0).collect::<Vec<_>>(),
        [1, 2],
        "both hosts number their Projects alike"
    );
    assert_eq!(active, ProjectId(2));
}

#[test]
fn combined_rail_switches_hosts_and_focuses_the_exact_project() {
    common::isolate_state();
    let mut hosts = Hosts {
        root: common::temp_dir("combined"),
        children: Vec::new(),
    };
    let bin = hosts.root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let local = common::unique_workspace_name();
    let remote = common::unique_workspace_name();
    let local_shell = bin.join("local-shell");
    let remote_shell = bin.join("remote-shell");
    script(&local_shell, "printf 'LOCAL-SHELL-ready\\n'; exec /bin/cat");
    script(
        &remote_shell,
        "printf 'REMOTE-SHELL-ready\\n'; exec /bin/cat",
    );
    let local_socket = hosts.start("here", &local, &local_shell, true);
    let remote_socket = hosts.start("there", &remote, &remote_shell, true);
    seed(&local_socket, "home", "notes");
    seed(&remote_socket, "kernel", "drivers");

    // The fixture SSH lands on the other host's roots for both the explicit
    // catalog query and the attach bridge. Anything else would be a new kind
    // of connection, which this feature must never open.
    script(
        &bin.join("ssh"),
        r#"
printf '%s\n' "$*" >> "$UT_TEST_SSH_LOG"
export XDG_RUNTIME_DIR="$UT_TEST_REMOTE_ROOT" XDG_STATE_HOME="$UT_TEST_REMOTE_ROOT" XDG_CONFIG_HOME="$UT_TEST_REMOTE_ROOT"
case "$*" in
    *machine-catalog*) exec "$UT_TEST_BINARY" machine-catalog ;;
esac
exec "$UT_TEST_BINARY" remote-bridge --protocol "$UT_TEST_PROTOCOL" "$UT_TEST_REMOTE"
"#,
    );
    let here = hosts.root.join("here");
    let there = hosts.root.join("there");
    let ssh_log = hosts.root.join("ssh.log");
    fs::write(&ssh_log, "").unwrap();
    uniterm_client::machines::update_at(&here.join("uniterm/machines.jsonl"), |_, id| {
        Ok(MachineEvent::Saved(MachineProfile {
            id,
            label: "Build".into(),
            target: "builder".into(),
            workspace: remote.clone(),
            enabled: true,
            icon: None,
            color: None,
        }))
    })
    .unwrap();

    let path = format!("{}:/usr/bin:/bin", bin.display());
    let protocol = uniterm_proto::WIRE_PROTOCOL_VERSION.to_string();
    let pty = PtyProcess::spawn(
        BIN,
        &["attach", &local],
        COLS,
        ROWS,
        None,
        &[
            ("XDG_RUNTIME_DIR", here.to_str().unwrap()),
            ("XDG_STATE_HOME", here.to_str().unwrap()),
            ("XDG_CONFIG_HOME", here.to_str().unwrap()),
            ("UT_TEST_BINARY", BIN),
            ("UT_TEST_PROTOCOL", &protocol),
            ("UT_TEST_REMOTE", &remote),
            ("UT_TEST_REMOTE_ROOT", there.to_str().unwrap()),
            ("UT_TEST_SSH_LOG", ssh_log.to_str().unwrap()),
            ("PATH", &path),
            ("TERM", "xterm-256color"),
        ],
    )
    .unwrap();
    pty.set_nonblocking().unwrap();
    let mut client = Attach {
        pty,
        screen: Terminal::new(COLS, ROWS),
    };
    client.wait_for("notes");
    // With no other host known there is nothing to combine: an ordinary rail,
    // and no connection was opened to find out.
    assert!(!client.screen.dump_text().contains("Local \u{00B7}"));
    assert_eq!(fs::read_to_string(&ssh_log).unwrap(), "");

    // One explicit refresh in Servers is what lists the remote Projects.
    let reply =
        uniterm_client::control_request(&local_socket, ControlCommand::ServersOpen).unwrap();
    assert!(reply.error.is_none(), "{:?}", reply.error);
    client.wait_for("Connected to Local");
    client.key(b"r");
    client.wait_for("Remote snapshot");
    client.key(b"\x1b");
    client.wait_screen("combined rail", |frame| {
        frame.contains("kernel") && frame.contains("drivers") && !frame.contains("Remote snapshot")
    });
    let rail = client.rail();
    let row = |text: &str| rail.iter().position(|line| line.contains(text)).unwrap();
    // Local first, then the saved Server; each card names its host.
    assert!(
        row("home") < row("notes") && row("notes") < row("kernel"),
        "{rail:#?}"
    );
    assert!(
        rail[row("home") + 1].contains("Local \u{00B7}"),
        "{rail:#?}"
    );
    assert!(
        rail[row("kernel") + 1].contains("Build \u{00B7}"),
        "{rail:#?}"
    );
    let discovery = fs::read_to_string(&ssh_log).unwrap();
    assert_eq!(discovery.lines().count(), 1, "{discovery}");

    // An idle combined rail is as quiet as an ordinary one.
    client.pump(Duration::from_millis(300));
    assert_eq!(
        client.pump(Duration::from_millis(400)),
        0,
        "idle rail wrote bytes"
    );
    assert_eq!(fs::read_to_string(&ssh_log).unwrap(), discovery);

    // Local to remote: Project 1 there, although Project 1 exists here too.
    client.click_card("kernel", "Build");
    client.wait_for("REMOTE-SHELL-ready");
    client.wait_active(&remote_socket, ProjectId(1));
    assert_eq!(
        state(&local_socket).0,
        ProjectId(2),
        "the local selection is untouched"
    );
    client.wait_screen("rail on the remote host", |frame| {
        frame.contains("Local \u{00B7}") && frame.contains("home") && frame.contains("notes")
    });
    let rail = client.rail();
    let row = |text: &str| rail.iter().position(|line| line.contains(text)).unwrap();
    // The order did not change with the host on screen.
    assert!(
        row("home") < row("notes") && row("notes") < row("kernel"),
        "{rail:#?}"
    );

    // Remote to local: Project 1 here, without touching the remote selection.
    client.click_card("home", "Local");
    client.wait_for("LOCAL-SHELL-ready");
    client.wait_active(&local_socket, ProjectId(1));
    assert_eq!(state(&remote_socket).0, ProjectId(1));
    client.wait_screen("rail back on Local", |frame| {
        frame.contains("Build \u{00B7}")
    });

    // The same selection from the keyboard. Both hosts have a Project named
    // "docs" with id 3; Quick actions names each one's host, and choosing the
    // remote one focuses it there and leaves the local "docs" unselected.
    for socket in [&local_socket, &remote_socket] {
        mutate(
            socket,
            ClientMessage::ProjectCreate {
                name: "docs".into(),
                root: "/tmp".into(),
            },
        );
        mutate(
            socket,
            ClientMessage::ProjectSwitch {
                project: ProjectId(1),
            },
        );
    }
    // The cache learns the remote "docs" from one explicit refresh.
    let reply =
        uniterm_client::control_request(&local_socket, ControlCommand::ServersOpen).unwrap();
    assert!(reply.error.is_none(), "{:?}", reply.error);
    client.wait_for("Connected to Local");
    client.key(b"r");
    client.wait_for("Remote snapshot");
    client.key(b"\x1b");
    client.wait_screen("both docs cards", |frame| {
        frame.matches("docs").count() >= 2 && !frame.contains("Remote snapshot")
    });
    let before = fs::read_to_string(&ssh_log).unwrap();
    client.key(b"\x01/");
    client.key(b"go to project docs");
    client.wait_screen("both docs entries", |frame| {
        frame.contains("Go to project: docs (Build)")
            && frame.matches("Go to project: docs").count() == 2
    });
    // Opening and searching the palette contacted no host.
    assert_eq!(fs::read_to_string(&ssh_log).unwrap(), before);
    client.key(b" build\r");
    client.wait_for("REMOTE-SHELL-ready");
    client.wait_active(&remote_socket, ProjectId(3));
    assert_eq!(
        state(&local_socket).0,
        ProjectId(1),
        "the local docs was not selected"
    );
    // One attach bridge, and no discovery, was all the keyboard path opened.
    let after = fs::read_to_string(&ssh_log).unwrap();
    let opened: Vec<_> = after[before.len()..].lines().collect();
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert!(!opened[0].contains("machine-catalog"), "{opened:?}");
    // From the remote host the local Project is reachable the same way.
    client.key(b"\x01/");
    client.key(b"go to project notes local");
    // The entries arrive with the server's hierarchy reply; Enter follows them.
    client.wait_for("Go to project: notes (Local)");
    client.key(b"\r");
    client.wait_for("LOCAL-SHELL-ready");
    client.wait_active(&local_socket, ProjectId(2));
    mutate(
        &remote_socket,
        ClientMessage::ProjectSwitch {
            project: ProjectId(1),
        },
    );
    client.wait_screen("rail back on Local again", |frame| {
        frame.contains("Build \u{00B7}")
    });

    // The remote card goes stale: Project 2 is selected there and Project 1
    // becomes something else. The click still connects, verifies, and then
    // focuses nothing rather than whatever now owns the id.
    mutate(
        &remote_socket,
        ClientMessage::ProjectSwitch {
            project: ProjectId(2),
        },
    );
    mutate(
        &remote_socket,
        ClientMessage::ProjectRename {
            project: ProjectId(1),
            name: "billing".into(),
        },
    );
    client.click_card("kernel", "Build");
    client.wait_for("changed on this host");
    assert_eq!(
        state(&remote_socket).0,
        ProjectId(2),
        "a stale card focused a Project"
    );
    // The keyboard step above left "notes" selected here; it is untouched.
    assert_eq!(state(&local_socket).0, ProjectId(2));
    // Dismissing the notice leaves the refreshed list on the remote host.
    client.key(b"\x1b");
    client.wait_screen("refreshed remote rail", |frame| {
        frame.contains("billing") && !frame.contains("changed on this host")
    });

    // A disabled Server's cards leave the rail and cannot be reached from it.
    client.click_card("home", "Local");
    client.wait_for("LOCAL-SHELL-ready");
    let before = fs::read_to_string(&ssh_log).unwrap();
    let reply =
        uniterm_client::control_request(&local_socket, ControlCommand::ServersOpen).unwrap();
    assert!(reply.error.is_none(), "{:?}", reply.error);
    client.wait_for("Connected to Local");
    client.key(b"e");
    client.key(b"\x1b");
    client.wait_screen("rail without the disabled Server", |frame| {
        !frame.contains("Build \u{00B7}") && !frame.contains("Connected to Local")
    });
    assert!(!client.screen.dump_text().contains("Local \u{00B7}"));
    assert_eq!(fs::read_to_string(&ssh_log).unwrap(), before);
}

#[test]
fn quick_actions_offer_no_other_host_while_the_setting_is_off() {
    common::isolate_state();
    let mut hosts = Hosts {
        root: common::temp_dir("combined-off"),
        children: Vec::new(),
    };
    let bin = hosts.root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let local = common::unique_workspace_name();
    let shell = bin.join("shell");
    script(&shell, "printf 'LOCAL-SHELL-ready\\n'; exec /bin/cat");
    let socket = hosts.start("here", &local, &shell, false);
    seed(&socket, "home", "notes");
    let here = hosts.root.join("here");
    // A fixture SSH that would answer discovery with a Project, and records use.
    let ssh_log = hosts.root.join("ssh.log");
    fs::write(&ssh_log, "").unwrap();
    script(
        &bin.join("ssh"),
        r#"printf '%s\n' "$*" >> "$UT_TEST_SSH_LOG"; exit 255"#,
    );
    uniterm_client::machines::update_at(&here.join("uniterm/machines.jsonl"), |_, id| {
        Ok(MachineEvent::Saved(MachineProfile {
            id,
            label: "Build".into(),
            target: "builder".into(),
            workspace: "default".into(),
            enabled: true,
            icon: None,
            color: None,
        }))
    })
    .unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let pty = PtyProcess::spawn(
        BIN,
        &["attach", &local],
        COLS,
        ROWS,
        None,
        &[
            ("XDG_RUNTIME_DIR", here.to_str().unwrap()),
            ("XDG_STATE_HOME", here.to_str().unwrap()),
            ("XDG_CONFIG_HOME", here.to_str().unwrap()),
            ("UT_TEST_SSH_LOG", ssh_log.to_str().unwrap()),
            ("PATH", &path),
            ("TERM", "xterm-256color"),
        ],
    )
    .unwrap();
    pty.set_nonblocking().unwrap();
    let mut client = Attach {
        pty,
        screen: Terminal::new(COLS, ROWS),
    };
    client.wait_for("notes");
    client.key(b"\x01/");
    client.key(b"go to project");
    client.wait_screen("local entries only", |frame| {
        frame.contains("Go to project: home") && frame.contains("Go to project: notes")
    });
    let frame = client.screen.dump_text();
    assert!(
        !frame.contains("(Build)") && !frame.contains("(Local)"),
        "{frame}"
    );
    // A saved Server and a closed setting: the palette reached no host.
    assert_eq!(fs::read_to_string(&ssh_log).unwrap(), "");
}
