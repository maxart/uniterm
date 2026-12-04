// A 1.2.33 engine refuses a handoff while it tracks any web server. The
// updater may stop such a listener only with consent, and only after tying
// the port to the Pane session through the Observatory list and the Pane's
// foreground process. The mock answers with the engine's real wire replies;
// the listener is a real process in its own session, as under a Pane shell.
use super::*;
use std::net::{TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Output};
use uniterm_proto::{DevServerEntry, PaneId};

const PANE: PaneId = PaneId(7);

/// The shell stands for the Pane's session leader. It hands the bound
/// socket to one background job and keeps no copy, so only the job owns
/// the port. The leader outlives the job, as a Pane shell does.
const PANE_SHELL: &str = "exec 3<&0 </dev/null
sleep 300 <&3 3<&- >/dev/null &
exec 3<&-
echo $!
wait
exec sleep 300";

struct DevServer {
    leader: Child,
    pid: i32,
    port: u16,
}

impl DevServer {
    fn start() -> Self {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        let mut shell = Command::new("/bin/sh");
        shell
            .args(["-c", PANE_SHELL])
            .stdin(Stdio::from(OwnedFd::from(socket)))
            .stdout(Stdio::piped());
        // SAFETY: setsid is async-signal-safe and borrows no process state.
        unsafe {
            shell.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut leader = shell.spawn().unwrap();
        drop(shell); // Close this process's copy of the listening socket.
        let mut line = String::new();
        BufReader::new(leader.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let pid: i32 = line.trim().parse().unwrap();
        // SAFETY: getsid only queries the given process ids.
        let (session, own) = unsafe { (libc::getsid(pid), libc::getsid(0)) };
        assert_eq!(session, leader.id() as i32);
        assert_ne!(session, own);
        assert_ne!(pid, session);
        Self { leader, pid, port }
    }

    fn listening(&self) -> bool {
        TcpStream::connect(("127.0.0.1", self.port)).is_ok()
    }

    fn leader_alive(&mut self) -> bool {
        self.leader.try_wait().unwrap().is_none()
    }

    fn entry(&self) -> DevServerEntry {
        DevServerEntry {
            label: "vite".into(),
            url: format!("http://localhost:{}", self.port),
            port: self.port,
            pane_id: PANE,
            project: uniterm_core::ProjectId(1),
            project_name: "web".into(),
            project_root: "/srv/web".into(),
            tab: 1,
            tab_name: "dev".into(),
            pane: 1,
        }
    }
}

impl Drop for DevServer {
    fn drop(&mut self) {
        // SAFETY: the leader is unreaped, so its id still names the
        // process group this fixture created with setsid.
        unsafe { libc::kill(-(self.leader.id() as i32), libc::SIGKILL) };
        let _ = self.leader.wait();
    }
}

/// The engine answers an Observatory request with three frames; the
/// updater must pick the development server list out of them.
fn observatory(workspace: &Workspace, entries: &[DevServerEntry]) {
    let mut stream = accept(&workspace.attach);
    let expected = encode_frame(&ClientMessage::Observatory);
    let mut bytes = vec![0; expected.len()];
    stream.read_exact(&mut bytes).unwrap();
    assert_eq!(bytes, expected);
    // One write: the client hangs up as soon as it has read the list.
    let reply = [
        encode_frame(&ServerMessage::Fleet { entries: vec![] }),
        encode_frame(&ServerMessage::DevServers {
            entries: entries.to_vec(),
        }),
        encode_frame(&ServerMessage::Waiting { items: vec![] }),
    ]
    .concat();
    stream.write_all(&reply).unwrap();
}

/// One ownership pass: serving build, listed servers, Pane foreground process.
fn survey(workspace: &Workspace, listed: &[DevServerEntry], foreground: i32) {
    workspace.build("1.2.33");
    observatory(workspace, listed);
    workspace.control(
        ControlCommand::AgentHookContext { pane: PANE },
        ControlResult::AgentHookContext {
            pane: PANE,
            foreground_pid: Some(foreground),
            invocation: None,
        },
    );
}

fn update(grant: bool) -> (Output, serde_json::Value, DevServer) {
    let mut install = Installation::new();
    let workspace = Workspace::new(&install.root, common::unique_workspace_name());
    let name = workspace.name.clone();
    let server = DevServer::start();
    let listed = [server.entry()];
    let foreground = server.pid;
    let engine = std::thread::spawn(move || {
        // The sweep meets the refusal, then identifies the listener.
        workspace.discover("1.2.33");
        observatory(&workspace, &listed);
        survey(&workspace, &listed, foreground);
        if !grant {
            return;
        }
        // Consent is followed by a second, complete ownership pass, and
        // by one more owner check immediately before the signal.
        survey(&workspace, &listed, foreground);
        workspace.build("1.2.33");
        // The engine drops the exited listener on a later probe.
        observatory(&workspace, &listed);
        observatory(&workspace, &[]);
        // Retry: owner check, build, empty list, Overwatch off, handoff.
        workspace.build("1.2.33");
        workspace.build("1.2.33");
        observatory(&workspace, &[]);
        workspace.overwatch(Operation::Status, false);
        workspace.activate(Some(ServerActivation {
            activated: true,
            version: "9.9.9".into(),
            error: None,
        }));
    });
    if grant {
        install.command.arg("--stop-dev-servers");
    }
    let output = install.command.output().unwrap();
    engine.join().unwrap();
    let result: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"));
    assert_eq!(result["installed"], true, "{result}");
    let reports = result["workspaces"].as_array().unwrap();
    assert_eq!(reports.len(), 1, "{result}");
    assert_eq!(reports[0]["workspace"], name);
    let report = reports[0].clone();
    (output, report, server)
}

#[test]
fn json_update_without_consent_reports_the_blocker_and_stops_nothing() {
    let (output, report, mut server) = update(false);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(report["activated"], false);
    assert_eq!(report["version"], "1.2.33");
    let error = report["error"].as_str().unwrap();
    assert!(error.contains("--stop-dev-servers"), "{error}");
    assert!(
        error.contains(&format!(
            "No development servers were stopped (ports {}).",
            server.port
        )),
        "{error}"
    );
    assert!(report.get("stopped_dev_ports").is_none(), "{report}");
    assert!(server.listening());
    assert!(server.leader_alive());
}

#[test]
fn explicit_grant_stops_only_the_listener_and_then_hands_off() {
    let (output, report, mut server) = update(true);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(report["activated"], true);
    assert_eq!(report["version"], "9.9.9");
    assert!(report["error"].is_null(), "{report}");
    assert_eq!(
        report["stopped_dev_ports"],
        serde_json::json!([server.port])
    );
    // The updater saw the exit; allow the kernel to finish closing the socket.
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.listening() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!server.listening());
    assert!(server.leader_alive());
}
