//! A local-to-remote round trip must keep the physical terminal and both shells alive.
mod common;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use uniterm_core::machine::{MachineEvent, MachineProfile};
use uniterm_proto::ControlCommand;
use uniterm_server::{pty::PtyProcess, Terminal};

const BIN: &str = env!("CARGO_BIN_EXE_ut");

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
    fn start(&mut self, workspace: &str, shell: &Path) -> PathBuf {
        self.start_with_env(workspace, shell, &[])
    }

    fn start_with_env(&mut self, workspace: &str, shell: &Path, env: &[(&str, &str)]) -> PathBuf {
        let child = Command::new(BIN)
            .args(["serve", workspace])
            .envs(env.iter().copied())
            .env("XDG_RUNTIME_DIR", &self.root)
            .env("XDG_STATE_HOME", &self.root)
            .env("XDG_CONFIG_HOME", &self.root)
            .env("SHELL", shell)
            .env_remove("UNITERM_SOCKET")
            .env_remove("UNITERM_PANE_ID")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.children.push(child);
        let socket = self.root.join("uniterm").join(format!("{workspace}.sock"));
        common::wait_for_socket(&socket);
        socket
    }
}

struct Attach {
    pty: PtyProcess,
    screen: Terminal,
    transcript: Vec<u8>,
}

impl Drop for Attach {
    fn drop(&mut self) {
        let _ = self.pty.kill();
    }
}

impl Attach {
    fn wait_for(&mut self, text: &str) {
        self.wait_screen(text, |frame| frame.contains(text));
    }
    fn wait_screen(&mut self, expected: &str, matches: impl Fn(&str) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut buf = [0; 8192];
        while Instant::now() < deadline {
            match self.pty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    self.transcript.extend_from_slice(&buf[..n]);
                    self.screen.feed(&buf[..n]);
                    if !self.screen.synchronized_output() && matches(&self.screen.dump_text()) {
                        return;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => panic!("terminal: {e}"),
            }
        }
        panic!("missing {expected:?}: {}", self.screen.dump_text());
    }

    /// Resolve ASCII fixture labels in the rendered cell grid, including after wide glyphs.
    fn click_label(&mut self, label: &str, button: u8) {
        assert!(label.is_ascii());
        if !self.screen.dump_text().contains(label) {
            self.wait_for(label);
        }
        let grid = self.screen.grid();
        let (x, y) = (0..grid.height())
            .find_map(|y| {
                (0..=grid.width().saturating_sub(label.len() as u16)).find_map(|x| {
                    label
                        .chars()
                        .enumerate()
                        .all(|(dx, ch)| grid.get(x + dx as u16, y).ch == ch)
                        .then_some((x + 1, y + 1))
                })
            })
            .unwrap_or_else(|| panic!("missing {label:?} in {}", self.screen.dump_text()));
        self.key(format!("\x1b[<{button};{x};{y}M\x1b[<{button};{x};{y}m").as_bytes());
    }

    fn key(&mut self, bytes: &[u8]) {
        assert_eq!(self.pty.write_some(bytes).unwrap(), bytes.len());
    }
}

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn open_servers(socket: &Path) {
    let reply = uniterm_client::control_request(socket, ControlCommand::ServersOpen).unwrap();
    assert!(reply.error.is_none(), "{:?}", reply.error);
}

#[test]
fn server_switch_keeps_one_terminal_and_returns_to_the_original_shell() {
    common::isolate_state();
    let mut hosts = Hosts {
        root: common::temp_dir("switch"),
        children: Vec::new(),
    };
    let bin = hosts.root.join("bin");
    fs::create_dir(&bin).unwrap();
    fs::create_dir_all(hosts.root.join("uniterm")).unwrap();
    fs::write(
        hosts.root.join("uniterm/uniterm.conf"),
        "sidebar = true\nauto-install-connectors = false\nauto-update-connectors = false\n",
    )
    .unwrap();
    let local = common::unique_workspace_name();
    let remote = common::unique_workspace_name();
    let local_shell = bin.join("local-shell");
    let remote_shell = bin.join("remote-shell");
    script(
        &local_shell,
        "printf 'LOCAL-SHELL-%s-ready\\n' \"$$\"; exec /bin/cat",
    );
    script(
        &remote_shell,
        "printf 'REMOTE-SHELL-%s\\n' \"$$\"; exec /bin/cat",
    );
    let local_socket = hosts.start(&local, &local_shell);
    let remote_socket = hosts.start(&remote, &remote_shell);
    script(
        &bin.join("ssh"),
        r#"
for arg in "$@"; do
    case "$arg" in
        slow) exec sleep 60 ;;
        dropped) printf 'UNITERM-REMOTE/1\n'; dd bs=1 count=8 of=/dev/null 2>/dev/null; exit 0 ;;
        denied) printf 'Permission denied (fixture).\n' >&2; exit 255 ;;
    esac
done
exec "$UT_TEST_BINARY" remote-bridge --protocol "$UT_TEST_PROTOCOL" "$UT_TEST_REMOTE"
"#,
    );
    let catalog = hosts.root.join("uniterm/machines.jsonl");
    for (label, target) in [
        ("Build", "builder"),
        ("Unavailable", "denied"),
        ("Slow", "slow"),
        ("Dropped", "dropped"),
    ] {
        uniterm_client::machines::update_at(&catalog, |_, id| {
            Ok(MachineEvent::Saved(MachineProfile {
                id,
                label: label.into(),
                target: target.into(),
                workspace: remote.clone(),
                enabled: true,
                icon: None,
                color: None,
            }))
        })
        .unwrap();
    }

    let path = format!("{}:/usr/bin:/bin", bin.display());
    let protocol = uniterm_proto::WIRE_PROTOCOL_VERSION.to_string();
    let root = hosts.root.to_str().unwrap();
    let pty = PtyProcess::spawn(
        BIN,
        &["attach", &local],
        110,
        30,
        None,
        &[
            ("XDG_RUNTIME_DIR", root),
            ("XDG_STATE_HOME", root),
            ("XDG_CONFIG_HOME", root),
            ("UT_TEST_BINARY", BIN),
            ("UT_TEST_PROTOCOL", &protocol),
            ("UT_TEST_REMOTE", &remote),
            ("PATH", &path),
            ("TERM", "xterm-256color"),
        ],
    )
    .unwrap();
    pty.set_nonblocking().unwrap();
    let mut client = Attach {
        pty,
        screen: Terminal::new(110, 30),
        transcript: Vec::new(),
    };
    client.wait_for("-ready");
    let screen = client.screen.dump_text();
    let (_, suffix) = screen.split_once("LOCAL-SHELL-").unwrap();
    let (pid, _) = suffix.split_once("-ready").unwrap();
    assert!(pid.parse::<u32>().is_ok());
    let original_marker = format!("LOCAL-SHELL-{pid}-ready");
    let local_pane = |socket: &Path| uniterm_client::pane_list(socket).unwrap().1[0].clone();
    let original = local_pane(&local_socket);
    // A Local click on Local keeps the current shell. Only a card press
    // connects, and the remote rail can return to the original attachment.
    client.click_label("Local", 0);
    let first_card = |screen: &Terminal| [3, 4, 5, 6].map(|y| screen.grid().get(0, y));
    let project = first_card(&client.screen);
    assert_eq!((project[0].ch, project[3].ch), ('▀', '▄'));
    client.click_label("Servers", 0);
    client.wait_for("SERVERS 4");
    assert_eq!(first_card(&client.screen), project);
    assert!(client.screen.dump_text().contains(&original_marker));
    let grid = client.screen.grid();
    let theme = uniterm_core::Theme::dark();
    for x in [0, 6, 8, 14, 16, 22] {
        let button = grid.get(x, 27);
        assert_eq!(button.bg, theme.status_bg);
        assert_eq!(button.fg, theme.foreground);
        assert_eq!(button.attrs, uniterm_core::Attrs::BOLD);
    }
    for x in [7, 15] {
        assert_eq!(grid.get(x, 27).bg, uniterm_core::Color::Default);
    }
    assert_eq!(grid.get(0, 28).ch, '─');
    assert_eq!(grid.get(0, 29).bg, theme.status_bg);
    assert_eq!(grid.get(22, 29).bg, theme.accent_muted);
    // A failed Connect reports the reason over the still-selected Servers
    // rail. Closing that dialog keeps the selection ready for another try.
    client.key(b"\x1b[B");
    client.wait_for("▸ Unavailable");
    client.click_label("Connect", 0);
    client.wait_for("Permission denied");
    assert!(client.screen.dump_text().contains("SERVERS 4"));
    assert_eq!(client.screen.grid().get(22, 29).bg, theme.accent_muted);
    client.key(b"\x1b");
    client.wait_screen("Servers picker", |frame| {
        frame.contains("▸ Unavailable") && !frame.contains("Permission denied")
    });
    client.key(b"\x1b[A");
    client.wait_for("▸ Build");
    client.click_label("Connect", 0);
    client.wait_for("REMOTE-SHELL-");
    client.click_label("Servers", 0);
    client.wait_for("SERVERS 4");
    client.click_label("Local", 0);
    client.wait_for(&original_marker);
    open_servers(&local_socket);
    client.wait_for("Connected to Local");
    client.key(b"\r");
    client.wait_for("REMOTE-SHELL-");
    open_servers(&remote_socket);
    client.wait_for(&format!("Connected to builder / {remote}"));

    // A failed remote-to-remote switch keeps the active endpoint available.
    client.key(b"\x1b[B\r");
    client.wait_for("Permission denied");
    assert!(client.screen.dump_text().contains("Connected to builder"));
    // A text readiness banner alone cannot replace a healthy remote session.
    client.key(b"\x1b[B\x1b[B\r");
    client.wait_screen("dropped bridge after readiness", |frame| {
        frame.contains("Attention: SSH bridge closed") && !frame.contains("Permission denied")
    });
    assert!(client.screen.dump_text().contains("Connected to builder"));
    client.key(b"l");
    client.wait_for(&original_marker);

    // Cancel a pending handshake. Input typed during it belongs to neither shell.
    open_servers(&local_socket);
    client.wait_for("Connected to Local");
    client.key(b"\x1b[B\x1b[B\r");
    client.wait_for("Connecting to slow");
    client.key(b"discard-me\x1b");
    client.wait_for("cancelled");
    client.key(b"\x1b");
    client.wait_screen("local Workspace after dismissal", |frame| {
        frame.contains("LOCAL-SHELL-")
            && !frame.contains("Connected to Local")
            && !frame.contains("Connecting to")
    });
    client.key(b"AFTER-RETURN\r");
    client.wait_for("AFTER-RETURN");
    assert!(!client.screen.dump_text().contains("discard-me"));
    assert_eq!(local_pane(&local_socket).id, original.id);
    assert!(uniterm_client::query_info(&remote_socket).is_ok());
    for (sequence, count) in [(b"\x1b[?1049h".as_slice(), 1), (b"\x1b[?1049l", 0)] {
        assert_eq!(
            client
                .transcript
                .windows(sequence.len())
                .filter(|w| *w == sequence)
                .count(),
            count
        );
    }
}

/// A detached server created through the UI outlives its attach client.
struct CreatedWorkspace(PathBuf);

impl Drop for CreatedWorkspace {
    fn drop(&mut self) {
        if self.0.exists() {
            let _ = uniterm_client::kill_server(&self.0);
        }
    }
}

fn create_from_dropdown(remote: bool) {
    common::isolate_state();
    let mut host = Hosts {
        root: common::temp_dir("ws-create"),
        children: Vec::new(),
    };
    let local_config = common::temp_dir("ws-frontend");
    let source = common::unique_workspace_name();
    let destination = common::unique_workspace_name();
    let shell = host.root.join("shell");
    script(
        &shell,
        r#"printf 'shell=%s\n' "${UNITERM_SOCKET##*/}"; exec /bin/cat"#,
    );
    fs::create_dir_all(host.root.join("uniterm")).unwrap();
    fs::write(
        host.root.join("uniterm/uniterm.conf"),
        "status-position = top\nauto-install-connectors = false\nauto-update-connectors = false\n",
    )
    .unwrap();
    let original = host.start(&source, &shell);
    let root = host.root.to_str().unwrap();
    let new_socket = original.with_file_name(format!("{destination}.sock"));
    let _cleanup = CreatedWorkspace(new_socket.clone());
    let bin = host.root.join("bin");
    fs::create_dir(&bin).unwrap();
    script(
        &bin.join("ssh"),
        r#"
export XDG_RUNTIME_DIR="$HOST_ROOT" XDG_STATE_HOME="$HOST_ROOT" XDG_CONFIG_HOME="$HOST_ROOT"
unset UNITERM_SOCKET UNITERM_PANE_ID
for command do :; done
case "$command" in
    *" $DEST --new-only"*) exec "$UT" remote-bridge --protocol "$PROTOCOL" "$DEST" --new-only ;;
    *" $SOURCE --new-only"*) exec "$UT" remote-bridge --protocol "$PROTOCOL" "$SOURCE" --new-only ;;
    *" $SOURCE;"*) exec "$UT" remote-bridge --protocol "$PROTOCOL" "$SOURCE" ;;
    *) echo "unexpected remote bridge request" >&2; exit 1 ;;
esac"#,
    );
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let front = if remote {
        local_config.to_str().unwrap()
    } else {
        root
    };
    let args = if remote {
        vec!["remote", "fixture", &source]
    } else {
        vec!["attach", &source]
    };
    let protocol = uniterm_proto::WIRE_PROTOCOL_VERSION.to_string();
    let pty = PtyProcess::spawn(
        BIN,
        &args,
        112,
        34,
        None,
        &[
            ("XDG_RUNTIME_DIR", front),
            ("XDG_STATE_HOME", front),
            ("XDG_CONFIG_HOME", front),
            ("HOST_ROOT", root),
            ("SOURCE", &source),
            ("DEST", &destination),
            ("PROTOCOL", &protocol),
            ("UT", BIN),
            ("PATH", &path),
            ("SHELL", shell.to_str().unwrap()),
            ("TERM", "xterm-256color"),
        ],
    )
    .unwrap();
    pty.set_nonblocking().unwrap();
    let mut client = Attach {
        pty,
        screen: Terminal::new(112, 34),
        transcript: Vec::new(),
    };
    let original_shell = format!("shell={source}.sock");
    client.wait_for(&original_shell);
    let open_form = |client: &mut Attach| {
        client.key(b"\x1b[<0;2;1M\x1b[<0;2;1m");
        client.wait_for("New Workspace...");
        let screen = client.screen.dump_text();
        let rows: Vec<_> = screen.lines().collect();
        let row = rows
            .iter()
            .position(|line| line.contains("New Workspace..."))
            .unwrap();
        assert!(rows[row - 1].contains("Open Workspace..."), "{screen}");
        client.click_label("New Workspace...", 0);
        client.wait_for("New Workspace - enter a name");
    };
    open_form(&mut client);
    client.key(b"bad/name\r");
    client.wait_for("ASCII");
    client.key(b"\x1b");
    client.wait_screen("cancel", |screen| {
        !screen.contains("New Workspace - enter a name") && screen.contains(&original_shell)
    });
    open_form(&mut client);
    client.key(format!("{source}\r").as_bytes());
    client.wait_for("already exists");
    client.key(&vec![0x7f; source.len()]);
    if remote {
        client.key(format!("{destination}\r").as_bytes());
    } else {
        client.key(destination.as_bytes());
        client.wait_screen("corrected Workspace name and action bar", |screen| {
            screen.contains(&destination)
                && !screen.contains("already exists")
                && screen.matches("┌─ New Wo").count() == 1
                && screen
                    .lines()
                    .any(|row| row.contains("apply") && row.contains("cancel"))
        });
        client.click_label("apply", 0);
    }
    client.wait_for(&format!("shell={destination}.sock"));
    assert!(uniterm_client::query_info(&original).is_ok());
    assert!(uniterm_client::query_info(&new_socket).is_ok());
    assert!(!local_config
        .join("uniterm")
        .join(format!("{destination}.sock"))
        .exists());
    let _ = fs::remove_dir_all(local_config);
}

#[test]
fn workspace_dropdown_creates_locally_and_preserves_source_on_error() {
    create_from_dropdown(false);
}

#[test]
fn workspace_dropdown_creates_on_the_attached_remote_host() {
    create_from_dropdown(true);
}

#[test]
fn create_only_bridge_refuses_a_stopped_workspace() {
    common::isolate_state();
    let mut host = Hosts {
        root: common::temp_dir("ws-dormant"),
        children: Vec::new(),
    };
    let name = common::unique_workspace_name();
    fs::create_dir_all(host.root.join("uniterm")).unwrap();
    fs::write(
        host.root.join("uniterm/uniterm.conf"),
        "auto-install-connectors = false\nauto-update-connectors = false\n",
    )
    .unwrap();
    let socket = host.start(&name, Path::new("/bin/sh"));
    assert!(uniterm_client::query_info(&socket).is_ok());
    uniterm_client::kill_server(&socket).unwrap();
    assert!(host.children[0].wait().unwrap().success());
    let output = Command::new(BIN)
        .args([
            "remote-bridge",
            "--protocol",
            &uniterm_proto::WIRE_PROTOCOL_VERSION.to_string(),
            &name,
            "--new-only",
        ])
        .env("XDG_RUNTIME_DIR", &host.root)
        .env("XDG_STATE_HOME", &host.root)
        .env("XDG_CONFIG_HOME", &host.root)
        .env_remove("UNITERM_SOCKET")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("already exists"));
    assert!(output.stdout.is_empty());
    assert!(!socket.exists());
}

/// Exercise both tab strips through the actual attach client, including cancelling
/// the chooser and preserving the identity of each running Pane after a move.
#[test]
fn root_and_subtab_context_menus_move_the_clicked_tab() {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use uniterm_core::ProjectId;
    use uniterm_proto::{encode_frame, ClientMessage, Command};

    common::isolate_state();
    let mut host = Hosts {
        root: common::temp_dir("move-menu"),
        children: Vec::new(),
    };
    fs::create_dir_all(host.root.join("uniterm")).unwrap();
    fs::write(
        host.root.join("uniterm/uniterm.conf"),
        "status-position = top\nsidebar = false\nauto-install-connectors = false\nauto-update-connectors = false\n",
    )
    .unwrap();
    let workspace = common::unique_workspace_name();
    let socket = host.start(&workspace, Path::new("/bin/sh"));
    let (_, source, _) =
        uniterm_client::workspace_request(&socket, ClientMessage::WorkspaceState).unwrap();
    let (_, destination, _) = uniterm_client::workspace_request(
        &socket,
        ClientMessage::ProjectCreate {
            name: "Move destination".into(),
            root: host.root.to_string_lossy().into_owned(),
        },
    )
    .unwrap();
    uniterm_client::workspace_request(&socket, ClientMessage::ProjectSwitch { project: source })
        .unwrap();
    let root = host.root.to_str().unwrap();
    let pty = PtyProcess::spawn(
        BIN,
        &["attach", &workspace],
        112,
        34,
        None,
        &[
            ("XDG_RUNTIME_DIR", root),
            ("XDG_STATE_HOME", root),
            ("XDG_CONFIG_HOME", root),
            ("TERM", "xterm-256color"),
        ],
    )
    .unwrap();
    pty.set_nonblocking().unwrap();
    let mut client = Attach {
        pty,
        screen: Terminal::new(112, 34),
        transcript: Vec::new(),
    };
    let mut setup = UnixStream::connect(&socket).unwrap();
    for request in [
        ClientMessage::RenameWindow {
            name: "RootMove".into(),
        },
        ClientMessage::Command(Command::NewStackTab),
        ClientMessage::RenameWindow {
            name: "ChildMove".into(),
        },
    ] {
        setup.write_all(&encode_frame(&request)).unwrap();
    }
    client.wait_for("2:ChildMove");
    let original = uniterm_client::pane_list(&socket).unwrap().1;
    let choose = |client: &mut Attach, tab: &str| {
        client.click_label(tab, 2);
        client.wait_for("Move to...");
        client.click_label("Move to...", 0);
        client.wait_for("Move destination");
    };
    let verify_owner = |label: &str, owner: ProjectId| {
        let pane = original.iter().find(|p| p.tab_name == label).unwrap();
        let after = uniterm_client::pane_list(&socket).unwrap().1;
        assert_eq!(
            after.iter().find(|p| p.id == pane.id).unwrap().project,
            owner
        );
    };
    choose(&mut client, "2:ChildMove");
    client.key(b"\x1b");
    client.wait_screen("dismissed move chooser", |screen| {
        screen.contains("2:ChildMove") && !screen.contains("Move destination")
    });
    verify_owner("ChildMove", source);
    for (label, visible) in [("ChildMove", "2:ChildMove"), ("RootMove", "1:RootMove")] {
        // While the stack is open the root label also appears on its second
        // row. Click the root strip only after the moved child's row is gone.
        if label == "RootMove" {
            let root_only = |s: &str| {
                s.lines().next().is_some_and(|row| row.contains(visible))
                    && !s.lines().skip(1).any(|row| row.contains(visible))
            };
            if !root_only(&client.screen.dump_text()) {
                client.wait_screen("root Tab after stack collapsed", root_only);
            }
        }
        choose(&mut client, visible);
        client.key(b"\r");
        client.wait_screen("moved tab", |screen| {
            !screen.contains(label) && !screen.contains("Move destination")
        });
        verify_owner(label, destination);
    }
    let (_, active, projects) =
        uniterm_client::workspace_request(&socket, ClientMessage::WorkspaceState).unwrap();
    assert_eq!(active, source);
    assert_eq!(
        projects
            .iter()
            .find(|project| project.id == source)
            .unwrap()
            .tabs,
        1
    );
}

#[test]
fn simultaneous_new_workspace_requests_have_one_owner() {
    common::isolate_state();
    let host = Hosts {
        root: common::temp_dir("new-race"),
        children: Vec::new(),
    };
    let runtime = host.root.join("uniterm");
    fs::create_dir_all(&runtime).unwrap();
    fs::write(
        runtime.join("uniterm.conf"),
        "auto-install-connectors = false\nauto-update-connectors = false\n",
    )
    .unwrap();
    let name = common::unique_workspace_name();
    let socket = runtime.join(format!("{name}.sock"));
    let _cleanup = CreatedWorkspace(socket.clone());
    let start = || {
        Command::new(BIN)
            .args([
                "remote-bridge",
                "--protocol",
                &uniterm_proto::WIRE_PROTOCOL_VERSION.to_string(),
                &name,
                "--new-only",
            ])
            .env("XDG_RUNTIME_DIR", &host.root)
            .env("XDG_STATE_HOME", &host.root)
            .env("XDG_CONFIG_HOME", &host.root)
            .env_remove("UNITERM_SOCKET")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let results = [start(), start()].map(|child| child.wait_with_output().unwrap());
    assert_eq!(
        results
            .iter()
            .filter(|output| output.status.success())
            .count(),
        1,
        "{results:?}"
    );
    for result in results {
        assert_eq!(
            result.stdout.starts_with(b"UNITERM-REMOTE/"),
            result.status.success()
        );
    }
    assert!(uniterm_client::query_info(&socket).is_ok());
}

#[test]
fn clicking_a_wrapped_git_push_link_opens_the_full_merge_request_url() {
    common::isolate_state();
    let mut host = Hosts {
        root: common::temp_dir("mr-link"),
        children: Vec::new(),
    };
    let shell = host.root.join("shell");
    let url = "https://gitlab.example.com/very-long-organization/another-repository/-/merge_requests/new?merge_request%5Bsource_branch%5D=fix/wrapped-link-Z";
    script(
        &shell,
        &format!(
            "stty -echo; echo ready-for-push; read -r line; printf 'remote:   %s\\n' '{url}'; read -r line; i=0; while [ $i -lt 30 ]; do echo; i=$((i+1)); done; echo SCROLLED; exec /bin/cat"
        ),
    );
    let bin = host.root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    for opener in ["xdg-open", "open"] {
        script(&bin.join(opener), r#"printf '%s\n' "$1" >> "$OPENED_URLS""#);
    }
    let urls = host.root.join("opened");
    let workspace = common::unique_workspace_name();
    fs::create_dir_all(host.root.join("uniterm")).unwrap();
    fs::write(
        host.root.join("uniterm/uniterm.conf"),
        "sidebar = false\nauto-install-connectors = false\nauto-update-connectors = false\n",
    )
    .unwrap();
    host.start(&workspace, &shell);
    let root = host.root.to_str().unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let pty = PtyProcess::spawn(
        BIN,
        &["attach", &workspace],
        70,
        20,
        None,
        &[
            ("XDG_RUNTIME_DIR", root),
            ("XDG_STATE_HOME", root),
            ("XDG_CONFIG_HOME", root),
            ("TERM", "xterm-256color"),
            ("OPENED_URLS", urls.to_str().unwrap()),
            ("PATH", &path),
        ],
    )
    .unwrap();
    pty.set_nonblocking().unwrap();
    let mut client = Attach {
        pty,
        screen: Terminal::new(70, 20),
        transcript: Vec::new(),
    };
    client.wait_for("ready-for-push");
    client.key(b"push\r");
    // A single cell at the very end works even if the last word also wraps.
    client.wait_screen("printed merge request", |screen| {
        screen.contains("https://") && screen.contains('Z')
    });
    let screen = client.screen.dump_text();
    let lines: Vec<_> = screen.lines().collect();
    let first = lines
        .iter()
        .position(|row| row.contains("https://"))
        .unwrap();
    let last = lines.iter().position(|row| row.contains('Z')).unwrap();
    assert!(last > first, "{screen}");
    let click_link = |client: &mut Attach, label: &str, expected: usize| {
        client.click_label(label, 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let actual = fs::read_to_string(&urls).unwrap_or_default();
            let opened: Vec<_> = actual.lines().collect();
            if opened.len() >= expected {
                assert_eq!(opened, vec![url; expected]);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "click {expected} on {label:?}: opener received {actual:?}, screen {}",
                client.screen.dump_text()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    click_link(&mut client, "https://", 1);
    click_link(&mut client, "Z", 2);
    // The child prints its acknowledgement after all scrollback has arrived.
    client.key(b"advance\r");
    client.wait_screen("link scrolled out", |screen| {
        screen.contains("SCROLLED") && !screen.contains("https://")
    });
    client.key(b"\x01[");
    client.wait_for("[COPY");
    client.key(b"g");
    client.wait_screen("link in scrollback", |screen| {
        screen.contains("[COPY 1/") && screen.contains("https://") && screen.contains('Z')
    });
    click_link(&mut client, "Z", 3);
}

#[test]
fn clone_from_remote_project_dialog_opens_the_checkout_on_the_attached_host() {
    common::isolate_state();
    let mut host = Hosts {
        root: common::temp_dir("clone-ui"),
        children: Vec::new(),
    };
    let front = host.root.join("client");
    let ssh_dir = front.join("bin");
    fs::create_dir_all(&ssh_dir).unwrap();
    let git_repo = host.root.join("upstream");
    fs::create_dir(&git_repo).unwrap();
    let git = |args: &[&str]| {
        assert!(Command::new("git")
            .args(args)
            .current_dir(&git_repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap()
            .status
            .success())
    };
    git(&["init", "-q"]);
    fs::write(git_repo.join("fixture.txt"), "cloned on attached host").unwrap();
    git(&["add", "fixture.txt"]);
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "commit",
        "-qm",
        "initial",
    ]);
    let url = "https://gitlab.example/group/widget.git";
    let config = host.root.join("host-gitconfig");
    fs::write(
        &config,
        format!(
            "[url \"file://{}\"]\n  insteadOf = {url}\n",
            git_repo.display()
        ),
    )
    .unwrap();
    let workspace = common::unique_workspace_name();
    let shell = host.root.join("test-shell");
    script(
        &shell,
        "echo shell-ready; if test -f fixture.txt; then cat fixture.txt; fi; exec /bin/cat",
    );
    fs::create_dir_all(host.root.join("uniterm")).unwrap();
    fs::write(
        host.root.join("uniterm/uniterm.conf"),
        "sidebar = false\nauto-install-connectors = false\nauto-update-connectors = false\n",
    )
    .unwrap();
    let host_home = host.root.clone();
    let socket = host.start_with_env(
        &workspace,
        &shell,
        &[
            ("HOME", host_home.to_str().unwrap()),
            ("GIT_CONFIG_GLOBAL", config.to_str().unwrap()),
        ],
    );
    script(
        &ssh_dir.join("ssh"),
        r#"
export XDG_RUNTIME_DIR="$HOST_ROOT" XDG_STATE_HOME="$HOST_ROOT" XDG_CONFIG_HOME="$HOST_ROOT"
unset UNITERM_SOCKET UNITERM_PANE_ID
exec "$APP" remote-bridge --protocol "$PROTOCOL" "$WORKSPACE"
"#,
    );
    let path = format!("{}:/usr/bin:/bin", ssh_dir.display());
    let frontend = front.to_str().unwrap();
    let protocol = uniterm_proto::WIRE_PROTOCOL_VERSION.to_string();
    let pty = PtyProcess::spawn(
        BIN,
        &["remote", "fixture", &workspace],
        110,
        30,
        None,
        &[
            ("XDG_RUNTIME_DIR", frontend),
            ("XDG_STATE_HOME", frontend),
            ("XDG_CONFIG_HOME", frontend),
            ("HOME", frontend),
            ("HOST_ROOT", host.root.to_str().unwrap()),
            ("APP", BIN),
            ("PROTOCOL", &protocol),
            ("WORKSPACE", &workspace),
            ("TERM", "xterm-256color"),
            ("PATH", &path),
        ],
    )
    .unwrap();
    pty.set_nonblocking().unwrap();
    let mut client = Attach {
        pty,
        screen: Terminal::new(110, 30),
        transcript: Vec::new(),
    };
    client.wait_for("shell-ready");
    client.key(b"\x01A");
    client.wait_for("clone");
    client.click_label("clone", 0);
    client.wait_for("Clone Repository");
    client.key(format!("{url}\r").as_bytes());
    client.wait_for("New folder");
    client.key(b"\r"); // Accept host-side ~/widget.
    client.wait_for("Project name");
    client.key(b"\r");
    client.wait_for("cloned on attached host");
    let (_, active, projects) =
        uniterm_client::workspace_request(&socket, uniterm_proto::ClientMessage::WorkspaceState)
            .unwrap();
    let opened = projects
        .iter()
        .find(|project| project.id == active)
        .unwrap();
    assert_eq!(opened.name, "widget");
    assert_eq!(
        Path::new(&opened.root),
        host.root.join("widget").canonicalize().unwrap()
    );
    assert_eq!(projects.len(), 2);
    assert!(!front.join("widget").exists());
    let origin = Command::new("git")
        .args(["config", "--get", "remote.origin.url"])
        .current_dir(&opened.root)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(origin.stdout).unwrap().trim(), url);

    // A second attempt reports the host's collision, leaves the existing
    // checkout and Project untouched, and can be dismissed without switching.
    client.key(b"\x01A");
    client.wait_for("Open Project");
    client.key(b"\x1b[Z");
    client.wait_for("Clone Repository");
    client.key(format!("{url}\r").as_bytes());
    client.wait_for("New folder");
    client.key(b"\r");
    client.wait_for("Project name");
    client.key(b"\r");
    client.wait_for("Destination already exists");
    client.key(b"\x1b");
    client.wait_for("cloned on attached host");
    let (_, still_active, after) =
        uniterm_client::workspace_request(&socket, uniterm_proto::ClientMessage::WorkspaceState)
            .unwrap();
    assert_eq!(still_active, active);
    assert_eq!(after.len(), projects.len());
    assert_eq!(
        fs::read_to_string(host.root.join("widget/fixture.txt")).unwrap(),
        "cloned on attached host"
    );

    // A second initiating client leaves in the same input batch. Its clone
    // still opens a Project on this host without stealing the first terminal.
    use std::io::{Read, Write};
    let mut other = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    other
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut request = uniterm_proto::encode_frame(&uniterm_proto::ClientMessage::ProjectClone {
        name: "background copy".into(),
        root: "~/background copy ".into(),
        url: url.into(),
    });
    request.extend(uniterm_proto::encode_frame(
        &uniterm_proto::ClientMessage::Detach,
    ));
    other.write_all(&request).unwrap();
    other.read_to_end(&mut Vec::new()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (_, focused, all) = uniterm_client::workspace_request(
            &socket,
            uniterm_proto::ClientMessage::WorkspaceState,
        )
        .unwrap();
        assert_eq!(focused, active);
        if let Some(copy) = all.iter().find(|p| p.name == "background copy") {
            let destination = host.root.join("background copy ").canonicalize().unwrap();
            assert_eq!(Path::new(&copy.root), destination);
            assert!(destination.join(".git").is_dir());
            assert!(!host.root.join("background copy").exists());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the disconnected client's clone did not open"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
