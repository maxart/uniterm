//! Exercise the actual source coordinator and replacement executable on private
//! runtime and state directories. The only fixture seam is release discovery.
mod common;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use uniterm_core::overwatch::{Operation, Phase, State};
use uniterm_proto::{
    encode_frame, ClientMessage, ControlCommand, ControlResult, FrameDecoder, MouseKind,
    ServerMessage,
};

struct Fixture(Child, std::path::PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(mut c) = UnixStream::connect(&self.1) {
            let _ = c.write_all(&encode_frame(&ClientMessage::KillServer));
        }
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// Ask the fixture launcher to start only the candidate under this soft
/// descriptor limit. The source engine and the harness keep their own limits.
const CANDIDATE_NOFILE: &str = "UNITERM_FIXTURE_CANDIDATE_NOFILE";
/// Where the fixture launcher records the candidate it started last.
const CANDIDATE_PID: &str = "UNITERM_FIXTURE_CANDIDATE_PID";
/// Turns this test binary into the foreground TCP server of a Pane.
const LISTEN: &str = "UNITERM_FIXTURE_LISTEN";

fn launch(workspace: &str, _: &str, channel: UnixStream) -> std::io::Result<Option<Child>> {
    let mut command = if std::env::var_os(CANDIDATE_NOFILE).is_some() {
        // Exec a fresh helper first so the source engine's CLOEXEC handles have
        // disappeared before we simulate the replacement's descriptor table.
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.args([
            "--exact",
            "installed_engine_preserves_two_shells_and_an_open_client",
            "--nocapture",
        ])
        .env("UNITERM_FIXTURE_EXEC_CANDIDATE", workspace);
        cmd
    } else {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_uniterm"));
        cmd.args(["--internal-live-server", workspace]);
        cmd
    };
    command.stdin(Stdio::from(OwnedFd::from(channel)));
    let child = command.spawn()?;
    if let Some(file) = std::env::var_os(CANDIDATE_PID) {
        std::fs::write(file, child.id().to_string())?;
    }
    Ok(Some(child))
}

fn send(stream: &mut UnixStream, request: ClientMessage) {
    stream.write_all(&encode_frame(&request)).unwrap();
}

fn reply(stream: &mut UnixStream) -> ServerMessage {
    let mut decoder = FrameDecoder::new();
    let mut buf = [0; 8192];
    loop {
        let n = stream.read(&mut buf).unwrap();
        assert_ne!(n, 0, "serving engine closed its client");
        decoder.push(&buf[..n]);
        if let Some(response) = decoder.decode().unwrap() {
            return response;
        }
    }
}

fn upgrade(path: &Path, release: &str) -> Result<String, String> {
    let mut peer = UnixStream::connect(path).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(25)))
        .unwrap();
    send(
        &mut peer,
        ClientMessage::UpgradeServer {
            release: release.into(),
        },
    );
    match reply(&mut peer) {
        ServerMessage::ServerUpgradeResult(report) => report.error.map_or(Ok(report.version), Err),
        other => panic!("unexpected upgrade response: {other:?}"),
    }
}

fn fixture_source(name: &str, state: &Path, runtime: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "installed_engine_preserves_two_shells_and_an_open_client",
            "--nocapture",
        ])
        .env("UNITERM_FIXTURE_SERVE", name)
        .env("XDG_STATE_HOME", state)
        .env("XDG_RUNTIME_DIR", runtime)
        .env("XDG_CONFIG_HOME", runtime)
        .current_dir(runtime);
    command
}

fn complete_upgrade(path: &Path) {
    let version = uniterm_proto::BUILD_VERSION;
    let release = format!("v{version}");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let started = Instant::now();
        match upgrade(path, &release) {
            Ok(actual) => {
                eprintln!(
                    "Workspace activation including preparation: {:?}",
                    started.elapsed()
                );
                assert_eq!(actual, version);
                break;
            }
            Err(error)
                if (error.contains("pending") || error.contains("operation in progress"))
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(error) => panic!("upgrade failed: {error}"),
        }
    }
}

#[test]
fn installed_engine_preserves_two_shells_and_an_open_client() {
    if let Some(name) = std::env::var_os("UNITERM_FIXTURE_EXEC_CANDIDATE") {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let low = std::env::var(CANDIDATE_NOFILE)
            .unwrap()
            .parse::<libc::rlim_t>()
            .unwrap();
        let inherited = std::env::var("UNITERM_FIXTURE_INHERITED_FILES")
            .unwrap()
            .parse::<usize>()
            .unwrap();
        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: this helper is disposable and about to exec the replacement.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) },
            0
        );
        limits.rlim_cur = low.min(limits.rlim_max);
        if std::env::var_os("UNITERM_FIXTURE_FIXED_LIMIT").is_some() {
            limits.rlim_max = limits.rlim_cur;
        }
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limits) }, 0);
        let null = std::fs::File::open("/dev/null").unwrap();
        for _ in 0..inherited {
            // dup deliberately creates a non-CLOEXEC handle for the candidate.
            assert!(unsafe { libc::dup(null.as_raw_fd()) } >= 0);
        }
        let error = Command::new(env!("CARGO_BIN_EXE_uniterm"))
            .arg("--internal-live-server")
            .arg(name)
            .exec();
        panic!("exec fixture candidate: {error}");
    }
    if let Some(name) = std::env::var_os("UNITERM_FIXTURE_SERVE") {
        uniterm_server::server::handoff::register_launcher(launch);
        uniterm_server::server::run_server(
            &uniterm_server::server::default_socket_path(name.to_str().unwrap()),
            "/bin/sh",
            &[],
        )
        .unwrap();
        return;
    }
    let state = common::isolate_state();
    let runtime = common::temp_dir("live-update");
    let name = common::unique_workspace_name();
    let path = runtime.join("uniterm").join(format!("{name}.sock"));
    let child = fixture_source(&name, &state, &runtime).spawn().unwrap();
    let mut fixture = Fixture(child, path.clone());
    common::wait_for_socket(&path);
    let mut peer = UnixStream::connect(&path).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    send(
        &mut peer,
        ClientMessage::Command(uniterm_proto::Command::NewWindow),
    );
    send(&mut peer, ClientMessage::ListInfo);
    assert!(matches!(
        reply(&mut peer),
        ServerMessage::Info { panes: 2, .. }
    ));
    // Keep a pre-rename client open through transfer and connect the updater
    // through the new path. Both still have the original kernel bind address.
    let renamed = common::unique_workspace_name();
    send(
        &mut peer,
        ClientMessage::RenameSession {
            name: renamed.clone(),
        },
    );
    assert!(matches!(reply(&mut peer), ServerMessage::Workspace { name, .. } if name == renamed));
    let path = path.with_file_name(format!("{renamed}.sock"));
    common::wait_for_socket(&path);
    fixture.1 = path.clone();
    let panes = uniterm_client::pane_list(&path).unwrap().1;
    let record = |phase: &str| {
        for pane in &panes {
            let name = format!("{phase}-{}", pane.id.0);
            let marker = runtime.join(&name);
            let target = uniterm_server::workflow::shell_quote(&marker.to_string_lossy());
            let command =
                format!("printf '%s' \"$$\" > {target}.tmp && mv {target}.tmp {target}\n");
            assert_eq!(
                uniterm_client::pane_send(&path, pane.id, command.into_bytes()).unwrap(),
                Some(true)
            );
            common::wait_for_socket(&marker);
        }
    };
    record("before");
    assert!(upgrade(&path, "v0.0.0").unwrap_err().contains("release"));
    complete_upgrade(&path);
    assert!(fixture.0.wait().unwrap().success());
    send(&mut peer, ClientMessage::ListInfo);
    assert!(matches!(
        reply(&mut peer),
        ServerMessage::Info { panes: 2, .. }
    ));
    record("after");
    for pane in panes {
        let before = std::fs::read(runtime.join(format!("before-{}", pane.id.0))).unwrap();
        assert!(!before.is_empty());
        assert_eq!(
            before,
            std::fs::read(runtime.join(format!("after-{}", pane.id.0))).unwrap()
        );
    }
    send(&mut peer, ClientMessage::KillServer);
    let deadline = Instant::now() + Duration::from_secs(10);
    while path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!path.exists());
    std::fs::remove_dir_all(runtime).unwrap();
}

fn install_test_provider(bin: &Path, runtime: &Path) {
    std::fs::create_dir_all(runtime.join("codex-home/sessions")).unwrap();
    let fake = bin.join("codex");
    std::fs::write(&fake, r#"#!/bin/sh
printf '\033]777;notify;uniterm://cli-agent;{"agent":"codex","event":"idle","session_id":"update-chat"}\007'
echo "$$" >> "$OW_TEST_DIR/launches"
while IFS= read -r line; do printf '%s:%s\n' "$$" "$line" >> "$OW_TEST_DIR/replies"; done
"#).unwrap();
    std::fs::set_permissions(fake, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn overwatch(path: &Path, operation: Operation) -> State {
    let response =
        uniterm_client::control_request(path, ControlCommand::Overwatch { operation }).unwrap();
    assert!(response.error.is_none(), "{:?}", response.error);
    let Some(ControlResult::Overwatch { state }) = response.result else {
        panic!("missing Overwatch state")
    };
    state
}

fn start_overwatch(path: &Path) -> State {
    overwatch(
        path,
        Operation::Configure {
            provider: "codex".into(),
            project: None,
            model: None,
            manage: false,
        },
    );
    overwatch(path, Operation::Enable);
    wait_for_chat(path)
}

fn wait_for_chat(path: &Path) -> State {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = overwatch(path, Operation::Status);
        if state.phase == Phase::Running && state.message.contains("idle") {
            break state;
        }
        assert!(Instant::now() < deadline, "{state:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn idle_overwatch_keeps_its_chat_across_live_update() {
    let state = common::isolate_state();
    let runtime = common::temp_dir("overwatch-update");
    let name = common::unique_workspace_name();
    let path = runtime.join("uniterm").join(format!("{name}.sock"));
    let bin = runtime.join("bin");
    std::fs::create_dir(&bin).unwrap();
    install_test_provider(&bin, &runtime);
    let child = fixture_source(&name, &state, &runtime)
        .env("CODEX_HOME", runtime.join("codex-home"))
        .env("OW_TEST_DIR", &runtime)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .spawn()
        .unwrap();
    let mut fixture = Fixture(child, path.clone());
    common::wait_for_socket(&path.with_extension("control.sock"));
    let before = start_overwatch(&path);
    assert!(before.invocation.is_some());
    let pane = before.pane.unwrap();
    let exchange = |text: &str| {
        assert_eq!(
            uniterm_client::pane_send(&path, pane, format!("{text}\n").into_bytes()).unwrap(),
            Some(true)
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let replies = std::fs::read_to_string(runtime.join("replies")).unwrap_or_default();
            if let Some(pid) = replies
                .lines()
                .find_map(|line| line.strip_suffix(&format!(":{text}")))
            {
                return pid.to_owned();
            }
            assert!(Instant::now() < deadline, "chat did not receive {text}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let pid = exchange("before-handoff");
    complete_upgrade(&path);
    assert!(fixture.0.wait().unwrap().success());
    assert_eq!(overwatch(&path, Operation::Status), before);
    assert_eq!(exchange("after-handoff"), pid);
    assert_eq!(
        std::fs::read_to_string(runtime.join("launches")).unwrap(),
        format!("{pid}\n")
    );
    drop(fixture);
}

#[test]
fn live_update_repairs_an_unlinked_runtime_lock_and_refuses_a_substituted_lock() {
    let state = common::isolate_state();
    let runtime = common::temp_dir("missing-claim");
    let name = common::unique_workspace_name();
    let path = runtime.join("uniterm").join(format!("{name}.sock"));
    let child = fixture_source(&name, &state, &runtime).spawn().unwrap();
    let mut fixture = Fixture(child, path.clone());
    common::wait_for_socket(&path);
    let pane = uniterm_client::pane_list(&path).unwrap().1[0].id;
    let shell_pid = |phase: &str| {
        let file = runtime.join(phase);
        let command = format!("echo $$ > {phase}.tmp && mv {phase}.tmp {phase}\n");
        assert_eq!(
            uniterm_client::pane_send(&path, pane, command.into_bytes()).unwrap(),
            Some(true)
        );
        common::wait_for_socket(&file);
        std::fs::read_to_string(file).unwrap()
    };
    let before = shell_pid("before");
    assert!(!before.trim().is_empty());
    let lock = path.with_extension("lock");
    std::fs::remove_file(&lock).unwrap();
    // Someone else's entry at the public name must survive unchanged.
    std::fs::write(&lock, b"substitute").unwrap();
    let release = format!("v{}", uniterm_proto::BUILD_VERSION);
    let error = upgrade(&path, &release).unwrap_err();
    assert!(error.contains(lock.to_str().unwrap()), "{error}");
    assert_eq!(std::fs::read(&lock).unwrap(), b"substitute");
    assert!(fixture.0.try_wait().unwrap().is_none());
    assert_eq!(shell_pid("after-refusal"), before);

    std::fs::remove_file(&lock).unwrap();
    complete_upgrade(&path);
    assert!(fixture.0.wait().unwrap().success());
    assert_eq!(shell_pid("after-handoff"), before);
    assert!(lock.is_file());
    // A different state root cannot claim the same socket while the new
    // engine owns the repaired runtime flock.
    let contender = Command::new(env!("CARGO_BIN_EXE_uniterm"))
        .args(["serve", &name])
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("XDG_CONFIG_HOME", &runtime)
        .env("XDG_STATE_HOME", runtime.join("other-state"))
        .output()
        .unwrap();
    assert!(!contender.status.success());
    assert!(String::from_utf8_lossy(&contender.stderr).contains("socket claim"));
}

/// Ask one Pane's shell for its own pid through a file published atomically.
fn shell_pid(path: &Path, runtime: &Path, pane: uniterm_core::PaneId, tag: &str) -> String {
    let marker = runtime.join(tag);
    let target = uniterm_server::workflow::shell_quote(&marker.to_string_lossy());
    let command = format!("printf '%s' \"$$\" > {target}.tmp && mv {target}.tmp {target}\n");
    assert_eq!(
        uniterm_client::pane_send(path, pane, command.into_bytes()).unwrap(),
        Some(true)
    );
    common::wait_for_socket(&marker);
    std::fs::read_to_string(marker).unwrap()
}

/// Read an attached client's stream until one message satisfies `wanted`.
fn until(
    stream: &mut UnixStream,
    decoder: &mut FrameDecoder,
    what: &str,
    wanted: impl Fn(&ServerMessage) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut buf = [0; 16384];
    loop {
        while let Ok(Some(message)) = decoder.decode::<ServerMessage>() {
            if wanted(&message) {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "attached client never saw {what}"
        );
        match stream.read(&mut buf) {
            Ok(0) => panic!("serving engine closed its attached client before {what}"),
            Ok(n) => decoder.push(&buf[..n]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(error) => panic!("attached client read failed: {error}"),
        }
    }
}

/// Poll the Workspace's tracked-server projection until it satisfies `wanted`.
fn wait_for_servers(
    path: &Path,
    timeout: Duration,
    what: &str,
    wanted: impl Fn(&[uniterm_proto::DevServerEntry]) -> bool,
) -> Vec<uniterm_proto::DevServerEntry> {
    let deadline = Instant::now() + timeout;
    loop {
        let entries = uniterm_client::development_servers(path);
        if let Ok(entries) = &entries {
            if wanted(entries) {
                return entries.clone();
            }
        }
        assert!(Instant::now() < deadline, "{what}: {entries:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn tcp_line(stream: &mut TcpStream) -> String {
    let mut line = Vec::new();
    let mut byte = [0];
    loop {
        stream.read_exact(&mut byte).unwrap();
        if byte[0] == b'\n' {
            return String::from_utf8(line).unwrap();
        }
        line.push(byte[0]);
    }
}

/// The Pane's development server. It binds once, announces itself the way a
/// real server does, greets every connection with `<pid> <parent pid>` and
/// then echoes, so a test can tell this process and its one listener from a
/// replacement. It runs until the Pane interrupts it.
fn serve_tcp_fixture(port_file: &Path) -> ! {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let staged = port_file.with_extension("tmp");
    std::fs::write(&staged, port.to_string()).unwrap();
    std::fs::rename(staged, port_file).unwrap();
    let mut out = std::io::stdout();
    writeln!(out, "Ready at http://localhost:{port}").unwrap();
    out.flush().unwrap();
    let greeting = format!(
        "{} {}\n",
        std::process::id(),
        std::os::unix::process::parent_id()
    );
    loop {
        let Ok((mut stream, _)) = listener.accept() else {
            continue;
        };
        let greeting = greeting.clone();
        std::thread::spawn(move || {
            if stream.write_all(greeting.as_bytes()).is_err() {
                return;
            }
            let mut buf = [0; 256];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if stream.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
}

#[test]
fn tracked_tcp_server_survives_live_update_and_its_liveness_watch_is_rearmed() {
    if let Some(port_file) = std::env::var_os(LISTEN) {
        serve_tcp_fixture(Path::new(&port_file));
    }
    let state = common::isolate_state();
    let runtime = common::temp_dir("tcp-update");
    let name = common::unique_workspace_name();
    let path = runtime.join("uniterm").join(format!("{name}.sock"));
    let child = fixture_source(&name, &state, &runtime).spawn().unwrap();
    let mut fixture = Fixture(child, path.clone());
    common::wait_for_socket(&path);
    let pane = uniterm_client::pane_list(&path).unwrap().1[0].id;
    let shell = shell_pid(&path, &runtime, pane, "before");
    assert!(!shell.is_empty());

    // A display stays attached through the transfer. It also selects the Web
    // Servers view, the only state in which the runtime probes for liveness.
    let mut display = UnixStream::connect(&path).unwrap();
    display
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    send(
        &mut display,
        ClientMessage::Attach {
            term: "xterm-256color".into(),
            cols: 100,
            rows: 30,
        },
    );
    let mut frames = FrameDecoder::new();

    // The server owns the Pane's foreground for the whole handoff.
    let port_file = runtime.join("port");
    let quote = |path: &Path| uniterm_server::workflow::shell_quote(&path.to_string_lossy());
    let test = "tracked_tcp_server_survives_live_update_and_its_liveness_watch_is_rearmed";
    let start = format!(
        "{LISTEN}={} {} --exact {test} --nocapture\n",
        quote(&port_file),
        quote(&std::env::current_exe().unwrap()),
    );
    assert_eq!(
        uniterm_client::pane_send(&path, pane, start.into_bytes()).unwrap(),
        Some(true)
    );
    common::wait_for_socket(&port_file);
    let port: u16 = std::fs::read_to_string(&port_file)
        .unwrap()
        .parse()
        .unwrap();
    let connect = || {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
    };
    // This connection is accepted before the update and used after it.
    let mut held = connect();
    let identity = tcp_line(&mut held);
    let (_, parent) = identity.split_once(' ').unwrap();
    assert_eq!(parent, shell, "the server is the Pane shell's child");

    let tracked = |entries: &[uniterm_proto::DevServerEntry]| {
        entries
            .iter()
            .filter(|entry| entry.port == port)
            .map(|entry| (entry.pane_id, entry.label.clone(), entry.url.clone()))
            .collect::<Vec<_>>()
    };
    let before = tracked(&wait_for_servers(
        &path,
        Duration::from_secs(10),
        "announced server was never tracked",
        |entries| tracked(entries).len() == 1,
    ));
    assert_eq!(before[0].0, pane);
    assert_eq!(before[0].2, format!("http://localhost:{port}"));

    send(
        &mut display,
        ClientMessage::Mouse {
            x: 95,
            y: 1,
            kind: MouseKind::Click,
        },
    );
    until(&mut display, &mut frames, "the Web Servers view", |m| {
        matches!(m, ServerMessage::RenderOps(ops)
            if String::from_utf8_lossy(ops).contains("WEB SERVERS"))
    });

    let socket_identity = || {
        let metadata = std::fs::metadata(&path).unwrap();
        (metadata.dev(), metadata.ino())
    };
    let attach_socket = socket_identity();
    complete_upgrade(&path);
    assert!(fixture.0.wait().unwrap().success());

    // The Workspace kept its attach socket and its already attached display.
    assert_eq!(socket_identity(), attach_socket);
    send(&mut display, ClientMessage::ListInfo);
    until(&mut display, &mut frames, "the surviving Pane count", |m| {
        matches!(m, ServerMessage::Info { panes: 1, .. })
    });
    // The same process still answers on the connection it accepted earlier
    // and accepts new ones on the same port: its listener was never rebound.
    held.write_all(b"after-handoff\n").unwrap();
    assert_eq!(tcp_line(&mut held), "after-handoff");
    let mut fresh = connect();
    assert_eq!(tcp_line(&mut fresh), identity);
    // The replacement engine imported the tracked entry unchanged.
    assert_eq!(
        tracked(&uniterm_client::development_servers(&path).unwrap()),
        before
    );

    // Only a liveness watch re-armed in the new runtime can notice the server
    // stopping: nothing else ever removes a tracked entry while its Pane lives.
    drop((held, fresh));
    assert_eq!(
        uniterm_client::pane_send(&path, pane, vec![3]).unwrap(),
        Some(true)
    );
    assert_eq!(shell_pid(&path, &runtime, pane, "after"), shell);
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
    wait_for_servers(
        &path,
        Duration::from_secs(45),
        "the new runtime never noticed the stopped server",
        |entries| tracked(entries).is_empty(),
    );
    drop(fixture);
}

#[test]
fn candidate_grows_a_low_soft_descriptor_limit_to_import_every_pane() {
    exercise_candidate_limit(24, 0, false);
}

#[test]
fn handoff_accounts_for_handles_unrelated_to_terminals() {
    exercise_candidate_limit(96, 80, false);
}

#[test]
fn fixed_recipient_limit_leaves_the_original_shells_and_client_alive() {
    exercise_candidate_limit(32, 0, true);
}

fn exercise_candidate_limit(low: u64, inherited: usize, fixed: bool) {
    const PANES: u32 = 28;
    let state = common::isolate_state();
    let runtime = common::temp_dir("nofile-update");
    let name = common::unique_workspace_name();
    let path = runtime.join("uniterm").join(format!("{name}.sock"));
    let candidate_pid = runtime.join("candidate.pid");
    let mut command = fixture_source(&name, &state, &runtime);
    command
        .env(CANDIDATE_NOFILE, low.to_string())
        .env("UNITERM_FIXTURE_INHERITED_FILES", inherited.to_string())
        .env(CANDIDATE_PID, &candidate_pid);
    if fixed {
        command.env("UNITERM_FIXTURE_FIXED_LIMIT", "1");
    }
    let child = command.spawn().unwrap();
    let mut fixture = Fixture(child, path.clone());
    common::wait_for_socket(&path);
    let mut peer = UnixStream::connect(&path).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    for _ in 1..PANES {
        send(
            &mut peer,
            ClientMessage::Command(uniterm_proto::Command::NewWindow),
        );
    }
    send(&mut peer, ClientMessage::ListInfo);
    assert!(matches!(
        reply(&mut peer),
        ServerMessage::Info { panes: PANES, .. }
    ));
    let panes = uniterm_client::pane_list(&path).unwrap().1;
    assert_eq!(panes.len(), PANES as usize);
    let shells = |phase: &str| -> Vec<String> {
        panes
            .iter()
            .map(|pane| {
                let pid = shell_pid(&path, &runtime, pane.id, &format!("{phase}-{}", pane.id.0));
                assert!(!pid.is_empty());
                pid
            })
            .collect()
    };
    let before = shells("before");

    if fixed {
        let error = upgrade(&path, &format!("v{}", uniterm_proto::BUILD_VERSION)).unwrap_err();
        assert!(
            error.contains("descriptor") || error.contains("handles"),
            "{error}"
        );
        assert!(fixture.0.try_wait().unwrap().is_none());
    } else {
        complete_upgrade(&path);
        assert!(fixture.0.wait().unwrap().success());
    }
    send(&mut peer, ClientMessage::ListInfo);
    assert!(matches!(
        reply(&mut peer),
        ServerMessage::Info { panes: PANES, .. }
    ));
    assert_eq!(shells("after"), before);

    #[cfg(target_os = "linux")]
    if !fixed {
        let pid = std::fs::read_to_string(&candidate_pid).unwrap();
        let limits = std::fs::read_to_string(format!("/proc/{pid}/limits")).unwrap();
        let row = limits
            .lines()
            .find_map(|line| line.strip_prefix("Max open files"))
            .unwrap();
        let mut columns = row.split_whitespace();
        // "unlimited" is the only value that is not a number.
        let mut number = || columns.next().unwrap().parse::<u64>().unwrap_or(u64::MAX);
        let (soft, hard) = (number(), number());
        // Three descriptors per Pane, the requesting client and fixed headroom.
        let wanted = inherited as u64 + 3 * u64::from(PANES) + 1 + 64;
        assert!(soft > low, "soft limit stayed at {soft}");
        assert!(soft >= wanted.min(hard), "soft={soft} hard={hard}");
        let open = std::fs::read_dir(format!("/proc/{pid}/fd"))
            .unwrap()
            .count() as u64;
        assert!(open > low, "{open} descriptors would have fit unraised");
    }
    drop(fixture);
}

// The fixture queries only its own disposable legacy child to place the
// update at a known point in that process's descriptor budget.
fn fixture_open_files(pid: u32) -> usize {
    #[cfg(target_os = "macos")]
    {
        let mut buffer = [0u64; 512];
        // SAFETY: proc_pidinfo writes at most the supplied aligned buffer.
        let bytes = unsafe {
            libc::proc_pidinfo(
                pid as i32,
                libc::PROC_PIDLISTFDS,
                0,
                buffer.as_mut_ptr().cast(),
                std::mem::size_of_val(&buffer) as i32,
            )
        };
        assert!(bytes > 0 && (bytes as usize) < std::mem::size_of_val(&buffer));
        bytes as usize / std::mem::size_of::<libc::proc_fdinfo>()
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::fs::read_dir(format!("/proc/{pid}/fd"))
            .unwrap()
            .count()
    }
}

#[test]
#[ignore = "scripts/test-live-server-update.sh supplies independently built release images"]
fn public_update_verifies_the_installed_pair_before_switching_engines() {
    use sha2::{Digest, Sha256};
    let release = std::path::PathBuf::from(
        std::env::var_os("UNITERM_TEST_RELEASE_DIR")
            .expect("run scripts/test-live-server-update.sh"),
    );
    let state = common::isolate_state();
    let runtime = common::temp_dir("release");
    let workspace = common::unique_workspace_name();
    let path = runtime.join("uniterm").join(format!("{workspace}.sock"));
    let install = runtime.join("bin");
    let tools = runtime.join("tools");
    std::fs::create_dir(&install).unwrap();
    std::fs::create_dir(&tools).unwrap();
    let legacy = std::env::var_os("UNITERM_TEST_LEGACY_SERVER");
    let source = legacy
        .clone()
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_uniterm").into());
    std::fs::copy(source, install.join("uniterm")).unwrap();
    let version = env!("CARGO_PKG_VERSION");
    let tag = format!("v{version}");
    let curl = tools.join("curl");
    std::fs::write(
        &curl,
        r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
    case "$1" in --output) shift; output=$1 ;; esac
    url=$1
    shift
done
case "$url" in
    "https://api.github.com/repos/maxart/uniterm/releases/tags/$FIXTURE_TAG"|"https://api.github.com/repos/maxart/uniterm/releases/latest")
        printf '{"tag_name":"%s","draft":false,"prerelease":false}' "$FIXTURE_TAG" > "$output" ;;
    "https://github.com/maxart/uniterm/releases/download/$FIXTURE_TAG/SHA256SUMS")
        cat "$FIXTURE_SUMS" > "$output" ;;
    *) exit 76 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
    let sums = runtime.join("sums");
    let log = std::fs::File::create(runtime.join("engine.log")).unwrap();
    install_test_provider(&tools, &runtime);
    let search_path = std::env::join_paths(
        std::iter::once(tools).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    const SOURCE_SOFT: usize = 160;
    let mut source = if legacy.is_some() {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", r#"ulimit -S -n "$1" && shift && exec "$@""#, "sh"])
            .arg(SOURCE_SOFT.to_string())
            .arg(install.join("uniterm"));
        command
    } else {
        Command::new(install.join("uniterm"))
    };
    let child = source
        .args(["serve", &workspace])
        .env("XDG_STATE_HOME", &state)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("SHELL", "/bin/sh")
        .env("CODEX_HOME", runtime.join("codex-home"))
        .env("OW_TEST_DIR", &runtime)
        .env("FIXTURE_TAG", &tag)
        .env("FIXTURE_SUMS", &sums)
        .env("PATH", &search_path)
        .current_dir(&runtime)
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    let mut fixture = Fixture(child, path.clone());
    common::wait_for_socket(&path);
    let pane = uniterm_client::pane_list(&path).unwrap().1[0].id;
    // The previous release runs its own verifier and SCM_RIGHTS exporter.
    // Keep an attachment and a fleet of live shells across the real ABI.
    let mut legacy_peer = legacy.as_ref().map(|_| {
        let mut peer = UnixStream::connect(&path).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        for _ in 1..40 {
            send(
                &mut peer,
                ClientMessage::Command(uniterm_proto::Command::NewWindow),
            );
        }
        send(&mut peer, ClientMessage::ListInfo);
        assert!(matches!(
            reply(&mut peer),
            ServerMessage::Info { panes: 40, .. }
        ));
        peer
    });
    let legacy_shells: Vec<_> = if legacy.is_some() {
        uniterm_client::pane_list(&path).unwrap().1.into_iter().map(|p| {
            assert_eq!(uniterm_client::pane_send(&path, p.id,
                b"i=0; while [ $i -lt 96 ]; do printf '%04d-%070d\\n' $i $i; i=$((i+1)); done\n".to_vec()).unwrap(), Some(true));
            let pid = shell_pid(&path, &runtime, p.id, &format!("before-{}", p.id.0));
            (p.id, pid)
        }).collect()
    } else {
        vec![]
    };
    let run = |command: &str| {
        let bytes = format!("{command}\n").into_bytes();
        assert_eq!(
            uniterm_client::pane_send(&path, pane, bytes).unwrap(),
            Some(true)
        );
    };
    run("saved=retained; printf '%s %s' \"$$\" \"$saved\" > before.tmp && mv before.tmp before");
    common::wait_for_socket(&runtime.join("before"));
    let platform = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "macos-arm64",
        ("linux", "x86_64") => "linux-x86_64",
        ("linux", "aarch64") => "linux-aarch64",
        _ => panic!("unqualified fixture platform"),
    };
    let mut lines = Vec::new();
    for name in ["uniterm", "ut"] {
        let staged = install.join("candidate");
        std::fs::copy(release.join(name), &staged).unwrap();
        let mut hash = Sha256::new();
        std::io::copy(&mut std::fs::File::open(&staged).unwrap(), &mut hash).unwrap();
        lines.push(format!("{:x}  {name}-{platform}\n", hash.finalize()));
        std::fs::rename(staged, install.join(name)).unwrap();
    }
    let request = |operation: &str| {
        let mut command = Command::new(install.join("ut"));
        command.arg("update").arg("--json");
        if !operation.is_empty() {
            command.args([operation, "--workspace", &workspace]);
        }
        let output = command
            .env_remove("UNITERM_SOCKET")
            .env("PATH", &search_path)
            .env("FIXTURE_TAG", &tag)
            .env("FIXTURE_SUMS", &sums)
            .env("XDG_STATE_HOME", &state)
            .env("XDG_RUNTIME_DIR", &runtime)
            .output()
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&output.stdout)
            .unwrap_or_else(|_| panic!("updater failed: {output:?}"))
    };
    std::fs::write(
        &sums,
        format!("{}{}  ut-{platform}\n", lines[0], "0".repeat(64)),
    )
    .unwrap();
    let refusal = request("--activate-server");
    assert!(
        refusal["error"]
            .as_str()
            .unwrap()
            .contains("checksum mismatch for ut"),
        "{refusal}"
    );
    assert!(fixture.0.try_wait().unwrap().is_none());
    std::fs::write(&sums, lines.concat()).unwrap();
    assert_ne!(
        request("--status")["server"]["version"],
        version,
        "fixture needs a stale serving build"
    );
    if let Some(peer) = legacy_peer.as_mut() {
        // Apply real source pressure with detachable clients. Keep the
        // requesting connection open so even a full server can answer it.
        let mut idle_clients = Vec::new();
        while fixture_open_files(fixture.0.id()) < SOURCE_SOFT - 1 {
            assert!(
                idle_clients.len() < 126,
                "fixture reached the client ceiling"
            );
            let mut client = UnixStream::connect(&path).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            send(&mut client, ClientMessage::ListInfo);
            assert!(matches!(reply(&mut client), ServerMessage::Info { .. }));
            idle_clients.push(client);
        }
        send(
            peer,
            ClientMessage::UpgradeServer {
                release: tag.clone(),
            },
        );
        let ServerMessage::ServerUpgradeResult(refused) = reply(peer) else {
            panic!("missing source refusal")
        };
        assert!(!refused.activated);
        assert_eq!(
            refused.error.as_deref(),
            Some("Too many open files (os error 24)")
        );
        drop(idle_clients);
        assert!(fixture.0.try_wait().unwrap().is_none());
    }
    let original_chat = start_overwatch(&path);
    let response = request("");
    assert_eq!(response["installed"], false, "{response}");
    assert_eq!(response["current"], version, "{response}");
    let result = &response["workspaces"][0];
    assert_eq!(result["workspace"], workspace, "{response}");
    assert_eq!(result["activated"], true, "{response}");
    assert_eq!(result["overwatch_restored"], true, "{response}");
    let restarted = wait_for_chat(&path);
    assert_ne!(restarted.pane, original_chat.pane);
    assert_eq!(restarted.provider, original_chat.provider);
    assert_eq!(restarted.manage, original_chat.manage);
    assert_eq!(result["version"], version);
    assert!(fixture.0.wait().unwrap().success());
    assert_eq!(request("--status")["server"]["version"], version);
    let unchanged = request("")["workspaces"][0].clone();
    assert_eq!(unchanged["activated"], false, "{unchanged}");
    assert!(unchanged["error"].is_null(), "{unchanged}");
    assert_eq!(unchanged["version"], version);
    assert_eq!(overwatch(&path, Operation::Status), restarted);
    let direct = request("--activate-server");
    assert_eq!(direct["activated"], false, "{direct}");
    assert!(direct["error"].is_null(), "{direct}");
    run("printf '%s %s' \"$$\" \"$saved\" > after.tmp && mv after.tmp after");
    common::wait_for_socket(&runtime.join("after"));
    let before = std::fs::read_to_string(runtime.join("before")).unwrap();
    assert!(before.ends_with(" retained"));
    assert_eq!(
        std::fs::read_to_string(runtime.join("after")).unwrap(),
        before
    );
    overwatch(&path, Operation::Disable);
    if let Some(mut peer) = legacy_peer.take() {
        send(&mut peer, ClientMessage::ListInfo);
        assert!(matches!(
            reply(&mut peer),
            ServerMessage::Info { panes: 40, .. }
        ));
        for (pane, pid) in legacy_shells {
            assert_eq!(
                shell_pid(&path, &runtime, pane, &format!("after-{}", pane.0)),
                pid
            );
        }
        send(&mut peer, ClientMessage::KillServer);
    } else {
        run("exit");
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!path.exists());
    std::fs::remove_dir_all(runtime).unwrap();
}
