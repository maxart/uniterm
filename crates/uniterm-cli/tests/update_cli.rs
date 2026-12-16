//! The public updater command checks once without starting a Workspace.
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
mod common;

// Another test may fork while this process has a file open for writing.
// Let a short-lived child own the destination writer so an unrelated child
// cannot inherit it and make the next exec fail with ETXTBSY.
fn copy_executable(source: &Path, destination: &Path) {
    let status = Command::new("cp")
        .arg(source)
        .arg(destination)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "copy fixture {source:?} to {destination:?}: {status}"
    );
    std::fs::set_permissions(destination, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn write_curl(destination: &Path, script: &str) {
    let source = destination.with_extension("sh");
    std::fs::write(&source, script).unwrap();
    copy_executable(&source, destination);
}

#[test]
fn update_check_uses_public_release_metadata_and_never_downloads_binaries() {
    let state = common::isolate_state();
    let runtime = common::temp_dir("update-runtime");
    let fixture = common::temp_dir("update-tools");
    let curl = fixture.join("curl");
    write_curl(
        &curl,
        r#"#!/bin/sh
output=
while [ "$#" -gt 0 ]; do
  case "$1" in --output) shift; output=$1 ;; esac
  last=$1
  shift
done
[ "$last" = https://api.github.com/repos/maxart/uniterm/releases/latest ] || exit 71
[ -n "$output" ] || exit 72
printf '{"tag_name":"v9.9.9","draft":false,"prerelease":false}' > "$output"
"#,
    );
    let output = Command::new(env!("CARGO_BIN_EXE_ut"))
        .args(["update", "--check", "--json"])
        .env("PATH", &fixture)
        .env("XDG_STATE_HOME", &state)
        .env("XDG_RUNTIME_DIR", &runtime)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["latest"], "v9.9.9");
    assert_eq!(result["update_available"], true);
    assert_eq!(result["installed"], false);
    assert_eq!(std::fs::read_dir(&runtime).unwrap().count(), 0);
    std::fs::remove_dir_all(fixture).unwrap();
    std::fs::remove_dir_all(runtime).unwrap();
}

fn check_with_curl(script: &str) -> std::process::Output {
    let state = common::isolate_state();
    let runtime = common::temp_dir("update-fallback-runtime");
    let fixture = common::temp_dir("update-fallback-tools");
    let curl = fixture.join("curl");
    write_curl(&curl, script);
    let output = Command::new(env!("CARGO_BIN_EXE_ut"))
        .args(["update", "--check", "--json"])
        .env("PATH", &fixture)
        .env("XDG_STATE_HOME", &state)
        .env("XDG_RUNTIME_DIR", &runtime)
        .output()
        .unwrap();
    assert_eq!(std::fs::read_dir(&runtime).unwrap().count(), 0);
    std::fs::remove_dir_all(fixture).unwrap();
    std::fs::remove_dir_all(runtime).unwrap();
    output
}

#[test]
fn update_check_recovers_from_api_403_using_public_stable_release_redirect() {
    let output = check_with_curl(
        r#"#!/bin/sh
[ "$1" = --disable ] || exit 70
head=false
while [ "$#" -gt 0 ]; do
  [ "$1" != --head ] || head=true
  last=$1
  shift
done
case "$last" in
  https://api.github.com/repos/maxart/uniterm/releases/latest)
    printf '403\n%s' "$last"
    printf 'curl: (56) The requested URL returned error: 403' >&2
    exit 56
    ;;
  https://github.com/maxart/uniterm/releases/latest)
    [ "$head" = true ] || exit 71
    printf '200\nhttps://github.com/maxart/uniterm/releases/tag/v9.9.9'
    ;;
  *) exit 72 ;;
esac
"#,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["latest"], "v9.9.9");
    assert_eq!(result["installed"], false);
}

#[test]
fn update_failure_identifies_both_blocked_endpoints_and_http_status() {
    let output = check_with_curl(
        r#"#!/bin/sh
for last do :; done
printf '403\n%s' "$last"
printf 'curl: (56) The requested URL returned error: 403' >&2
exit 56
"#,
    );
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("https://api.github.com/repos/maxart/uniterm/releases/latest"));
    assert!(error.contains("https://github.com/maxart/uniterm/releases/latest"));
    assert!(error.contains("HTTP 403"));
    assert!(error.contains("access restrictions or rate limiting"));
}

#[test]
fn offline_status_queries_only_the_selected_server_and_accepts_legacy_replies() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use uniterm_proto::{
        ControlCommand, ControlFrame, ControlRequest, ControlResponse, ControlResult,
        WorkspaceBuild,
    };
    let state = common::isolate_state();
    let runtime = common::temp_dir("status");
    let workspace = common::unique_workspace_name();
    let dir = runtime.join("uniterm");
    std::fs::create_dir(&dir).unwrap();
    let control = dir.join(format!("{workspace}.control.sock"));
    let listener = UnixListener::bind(control).unwrap();
    let selected = workspace.clone();
    let server = std::thread::spawn(move || {
        for build in [
            Some(WorkspaceBuild {
                live_handoff: None,
                version: "1.0.0".into(),
                wire_protocol: 7,
            }),
            None,
        ] {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: ControlRequest = serde_json::from_str(&line).unwrap();
            assert_eq!(request.workspace, selected);
            assert!(matches!(request.command, ControlCommand::Capabilities));
            let reply = ControlFrame::Response(ControlResponse::ok(
                request.id,
                ControlResult::Capabilities {
                    protocol_version: 1,
                    server_build: build,
                    capabilities: vec![],
                    max_frame_bytes: 1048576,
                    max_connections: 8,
                    max_queued_frames: 8,
                    max_queued_requests: 8,
                },
            ));
            serde_json::to_writer(reader.get_mut(), &reply).unwrap();
            reader.get_mut().write_all(b"\n").unwrap();
        }
    });
    for expected in [Some("1.0.0"), None] {
        let output = Command::new(env!("CARGO_BIN_EXE_ut"))
            .args(["update", "--status", "--workspace", &workspace, "--json"])
            .env("XDG_STATE_HOME", &state)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("UNITERM_SOCKET", dir.join("other.sock"))
            .env("PATH", &runtime)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let status: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(status["workspace"], workspace);
        assert_eq!(status["cli_version"], uniterm_proto::BUILD_VERSION);
        assert_eq!(status["server"]["version"].as_str(), expected);
        assert_eq!(
            status["server"]["wire_protocol"].as_u64(),
            expected.map(|_| 7)
        );
    }
    server.join().unwrap();
    std::fs::remove_dir_all(runtime).unwrap();
}

#[test]
fn missing_activation_acknowledgement_reports_an_unknown_outcome() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixListener;
    use uniterm_proto::{
        ControlFrame, ControlRequest, ControlResponse, ControlResult, WorkspaceBuild,
    };
    let state = common::isolate_state();
    let runtime = common::temp_dir("lost-ack");
    let workspace = common::unique_workspace_name();
    let dir = runtime.join("uniterm");
    std::fs::create_dir(&dir).unwrap();
    let control = UnixListener::bind(dir.join(format!("{workspace}.control.sock"))).unwrap();
    let attach = UnixListener::bind(dir.join(format!("{workspace}.sock"))).unwrap();
    let server = std::thread::spawn(move || {
        let mut reader = BufReader::new(control.accept().unwrap().0);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let request: ControlRequest = serde_json::from_str(&line).unwrap();
        let reply = ControlFrame::Response(ControlResponse::ok(
            request.id,
            ControlResult::Capabilities {
                protocol_version: 1,
                server_build: Some(WorkspaceBuild {
                    version: "1.0.0".into(),
                    wire_protocol: uniterm_proto::WIRE_PROTOCOL_VERSION,
                    live_handoff: Some(uniterm_server::server::handoff::CHECKPOINT_VERSION),
                }),
                capabilities: vec![],
                max_frame_bytes: 1048576,
                max_connections: 8,
                max_queued_frames: 8,
                max_queued_requests: 8,
            },
        ));
        serde_json::to_writer(reader.get_mut(), &reply).unwrap();
        reader.get_mut().write_all(b"\n").unwrap();
        let mut client = attach.accept().unwrap().0;
        let expected = uniterm_proto::encode_frame(&uniterm_proto::ClientMessage::UpgradeServer {
            release: "v9.9.9".into(),
        });
        let mut bytes = vec![0; expected.len()];
        client.read_exact(&mut bytes).unwrap();
        assert_eq!(bytes, expected);
        // EOF after receipt cannot tell the caller which process owns the PTYs.
    });
    let output = Command::new(env!("CARGO_BIN_EXE_ut"))
        .args([
            "update",
            "--activate-server",
            "--workspace",
            &workspace,
            "--version",
            "9.9.9",
            "--json",
        ])
        .env("XDG_STATE_HOME", &state)
        .env("XDG_RUNTIME_DIR", &runtime)
        .output()
        .unwrap();
    server.join().unwrap();
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(!output.status.success());
    assert_eq!(result["workspace"], workspace);
    assert_eq!(result.get("activated"), Some(&serde_json::Value::Null));
    assert!(result["error"]
        .as_str()
        .unwrap()
        .contains("outcome unknown"));
    std::fs::remove_dir_all(runtime).unwrap();
}

#[path = "automatic"]
mod automatic {
    mod legacy_consent;
    use super::common;
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    use uniterm_core::overwatch::{Operation, State};
    use uniterm_proto::{
        encode_frame, ClientMessage, ControlCommand, ControlFrame, ControlRequest, ControlResponse,
        ControlResult, ServerActivation, ServerMessage, WorkspaceBuild,
    };

    struct Installation {
        root: PathBuf,
        command: Command,
    }

    impl Installation {
        fn new() -> Self {
            let state = common::isolate_state();
            let root = common::temp_dir("update");
            let tools = root.join("tools");
            let install = root.join("bin");
            for directory in [&install, &tools, &root.join("uniterm")] {
                fs::create_dir(directory).unwrap();
            }
            super::copy_executable(Path::new(env!("CARGO_BIN_EXE_ut")), &install.join("ut"));
            let binary = b"#!/bin/sh\necho 'uniterm 9.9.9'\n";
            fs::write(root.join("asset"), binary).unwrap();
            let checksum = format!("{:x}", Sha256::digest(binary));
            let mut manifest = String::new();
            for platform in [
                "linux-x86_64",
                "linux-aarch64",
                "macos-arm64",
                "android-aarch64",
            ] {
                for name in ["uniterm", "ut"] {
                    manifest.push_str(&format!("{checksum}  {name}-{platform}\n"));
                }
            }
            fs::write(root.join("sums"), manifest).unwrap();
            let curl = tools.join("curl");
            super::write_curl(
                &curl,
                r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
  case "$1" in --output) shift; output=$1 ;; esac
  url=$1
  shift
done
case "$url" in
  */releases/latest) echo '{"tag_name":"v9.9.9","draft":false,"prerelease":false}' > "$output" ;;
  */v9.9.9/SHA256SUMS) /bin/cat "$FIXTURE/sums" > "$output" ;;
  */v9.9.9/ut-*|*/v9.9.9/uniterm-*) /bin/cat "$FIXTURE/asset" > "$output" ;;
  *) exit 70 ;;
esac
"#,
            );
            let mut command = Command::new(install.join("ut"));
            command
                .args(["update", "--json"])
                .env_remove("UNITERM_SOCKET")
                .env("XDG_STATE_HOME", state)
                .env("XDG_RUNTIME_DIR", &root)
                .env("FIXTURE", &root)
                .env("PATH", tools);
            Self { root, command }
        }
    }

    impl Drop for Installation {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    struct Workspace {
        name: String,
        control: UnixListener,
        attach: UnixListener,
    }

    impl Workspace {
        fn new(root: &Path, name: String) -> Self {
            let path = root.join("uniterm").join(format!("{name}.sock"));
            Self {
                control: UnixListener::bind(path.with_extension("control.sock")).unwrap(),
                attach: UnixListener::bind(path).unwrap(),
                name,
            }
        }

        fn read_control(&self, command: ControlCommand) -> (UnixStream, u64) {
            let stream = accept(&self.control);
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let request: ControlRequest = serde_json::from_str(&line).unwrap();
            assert_eq!(request.workspace, self.name);
            assert_eq!(request.command, command);
            (stream, request.id)
        }

        fn control(&self, command: ControlCommand, result: ControlResult) {
            let (mut stream, id) = self.read_control(command);
            serde_json::to_writer(
                &mut stream,
                &ControlFrame::Response(ControlResponse::ok(id, result)),
            )
            .unwrap();
            stream.write_all(b"\n").unwrap();
        }

        fn attach(&self, request: ClientMessage, reply: Option<ServerMessage>) {
            let mut stream = accept(&self.attach);
            let expected = encode_frame(&request);
            let mut bytes = vec![0; expected.len()];
            stream.read_exact(&mut bytes).unwrap();
            assert_eq!(bytes, expected);
            if let Some(reply) = reply {
                stream.write_all(&encode_frame(&reply)).unwrap();
            }
        }

        fn build(&self, version: &str) {
            self.control(
                ControlCommand::Capabilities,
                ControlResult::Capabilities {
                    protocol_version: 1,
                    capabilities: vec![],
                    max_frame_bytes: 1048576,
                    max_connections: 8,
                    max_queued_frames: 8,
                    max_queued_requests: 8,
                    server_build: Some(WorkspaceBuild {
                        version: version.into(),
                        wire_protocol: uniterm_proto::WIRE_PROTOCOL_VERSION,
                        live_handoff: Some(uniterm_server::server::handoff::CHECKPOINT_VERSION),
                    }),
                },
            );
        }

        fn discover(&self, version: &str) {
            self.attach(
                ClientMessage::ListInfo,
                Some(ServerMessage::Info {
                    windows: 1,
                    panes: 1,
                }),
            );
            self.build(version);
        }

        fn overwatch(&self, operation: Operation, enabled: bool) {
            self.control(
                ControlCommand::Overwatch { operation },
                ControlResult::Overwatch {
                    state: State {
                        enabled,
                        provider: "claude".into(),
                        model: Some("chosen".into()),
                        manage: true,
                        ..Default::default()
                    },
                },
            );
        }

        fn activate(&self, result: Option<ServerActivation>) {
            self.attach(
                ClientMessage::UpgradeServer {
                    release: "v9.9.9".into(),
                },
                result.map(ServerMessage::ServerUpgradeResult),
            );
        }
    }

    fn accept(listener: &UnixListener) -> UnixStream {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    return stream;
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("missing update request on {:?}: {e}", listener.local_addr()),
            }
        }
    }

    #[test]
    fn plain_update_reports_each_server_and_restores_overwatch_on_refusal() {
        let mut install = Installation::new();
        let name = common::unique_workspace_name();
        let busy = Workspace::new(&install.root, format!("{name}-a"));
        let ready = Workspace::new(&install.root, format!("{name}-b"));
        let current = Workspace::new(&install.root, format!("{name}-c"));
        let stale = install
            .root
            .join("uniterm")
            .join(format!("{name}-stopped.sock"));
        drop(UnixListener::bind(stale).unwrap());
        let server = std::thread::spawn(move || {
            busy.discover("1.0.0");
            busy.overwatch(Operation::Status, true);
            busy.overwatch(Operation::Disable, false);
            busy.activate(Some(ServerActivation {
                activated: false,
                version: "1.0.0".into(),
                error: Some("a workflow is busy".into()),
            }));
            // The server enabled Overwatch, but the socket closed before the
            // reply. Observing ON must finish cleanup without another Enable.
            drop(busy.read_control(ControlCommand::Overwatch {
                operation: Operation::Enable,
            }));
            busy.overwatch(Operation::Status, true);
            ready.discover("1.0.0");
            ready.overwatch(Operation::Status, false);
            ready.activate(None);
            ready.build("9.9.9");
            current.discover("9.9.9");
        });
        let output = install.command.output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let result: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"));
        assert_eq!(result["installed"], true);
        let reports = result["workspaces"].as_array().unwrap();
        assert_eq!(reports.len(), 3);
        assert_eq!(reports[0]["error"], "a workflow is busy");
        assert_eq!(reports[0]["overwatch_restored"], true);
        assert_eq!(reports[1]["version"], "9.9.9");
        assert!(reports[1]["error"].is_null());
        assert_eq!(reports[2]["activated"], false);
        assert!(reports[2].get("overwatch_restored").is_none());
        server.join().unwrap();
    }

    #[test]
    fn closing_the_updater_after_overwatch_stops_still_restores_it() {
        let mut install = Installation::new();
        let workspace = Workspace::new(&install.root, common::unique_workspace_name());
        let mut updater = install.command.stdout(Stdio::null()).spawn().unwrap();
        workspace.discover("1.0.0");
        workspace.overwatch(Operation::Status, true);
        workspace.overwatch(Operation::Disable, false);
        updater.kill().unwrap();
        updater.wait().unwrap();
        workspace.activate(Some(ServerActivation {
            activated: true,
            version: "9.9.9".into(),
            error: None,
        }));
        workspace.overwatch(Operation::Enable, true);
    }
}

#[test]
fn update_progress_animates_only_on_an_interactive_terminal() {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::process::Stdio;
    let state = common::isolate_state();
    let runtime = common::temp_dir("progress");
    let tools = common::temp_dir("progress-tools");
    write_curl(
        &tools.join("curl"),
        r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
  case "$1" in --output) shift; output=$1 ;; esac
  shift
done
if [ -n "$WAIT_FOR_FRAME" ]; then
  attempts=0
  while [ ! -f "$WAIT_FOR_FRAME" ] && [ "$attempts" -lt 50 ]; do
    /bin/sleep 0.1
    attempts=$((attempts + 1))
  done
fi
echo '{"tag_name":"v9.9.9","draft":false,"prerelease":false}' > "$output"
"#,
    );
    let command = |binary: &str| {
        let mut cmd = Command::new(binary);
        cmd.args(["update", "--check"])
            .env("PATH", &tools)
            .env("XDG_STATE_HOME", &state)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("TERM", "xterm");
        cmd
    };
    let plain = command(env!("CARGO_BIN_EXE_ut")).output().unwrap();
    assert!(plain.status.success());
    assert_eq!(plain.stderr, b"Checking the release...\n");
    let mut master = -1;
    let mut slave = -1;
    // SAFETY: openpty initializes the two owned descriptors on success.
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    let master = unsafe { std::fs::File::from_raw_fd(master) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave) };
    let mut cmd = command(env!("CARGO_BIN_EXE_uniterm"));
    let seen = tools.join("frame-seen");
    cmd.stderr(Stdio::from(slave)).env("WAIT_FOR_FRAME", &seen);
    let mut updater = cmd.stdout(Stdio::null()).spawn().unwrap();
    // Read the live terminal. Darwin can discard queued output when the last
    // slave closes. Bound every read so a missing spinner fails promptly.
    let expected = b"Checking the release... |\x08/";
    let mut frame = vec![0; expected.len()];
    let mut filled = 0;
    while filled < frame.len() {
        let mut descriptor = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll gets one live descriptor and a writable result slot.
        assert_eq!(
            unsafe { libc::poll(&mut descriptor, 1, 5000) },
            1,
            "read {filled} spinner bytes"
        );
        let count = (&master).read(&mut frame[filled..]).unwrap();
        assert!(count > 0, "unexpected end after {filled} spinner bytes");
        filled += count;
    }
    std::fs::write(seen, []).unwrap();
    assert!(updater.wait().unwrap().success());
    assert_eq!(frame, expected);
    let json = command(env!("CARGO_BIN_EXE_uniterm"))
        .arg("--json")
        .output()
        .unwrap();
    assert!(json.status.success() && json.stderr.is_empty());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&json.stdout).unwrap()["latest"],
        "v9.9.9"
    );
}
