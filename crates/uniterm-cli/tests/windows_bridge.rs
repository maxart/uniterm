//! Peer EOF must preserve all Windows replies preceding the ordered detach.
#![cfg(windows)]

mod common;
use std::io::Write;
use std::process::{Command, Stdio};
use uniterm_proto::{encode_frame, ClientMessage, FrameDecoder, ServerMessage};

#[test]
fn half_close_delivers_catalog_reply_and_detach_before_bridge_exits() {
    let root = common::isolate_state();
    let name = common::unique_workspace_name();
    let ut = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ut"));
        cmd.env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("XDG_STATE_HOME", &root)
            .env("XDG_CONFIG_HOME", root.join("config"));
        cmd
    };
    let mut host = ut().args(["serve", &name, "cmd.exe"]).spawn().unwrap();
    // The server here is independently owned; kill it even after a failed assertion.
    struct Host<'a>(&'a mut std::process::Child);
    impl Drop for Host<'_> {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _host = Host(&mut host);
    std::env::set_var("XDG_RUNTIME_DIR", root.join("runtime"));
    drop(
        uniterm_server::windows::wait_for_server(&name, std::time::Duration::from_secs(10))
            .unwrap(),
    );
    let mut child = ut()
        .args([
            "remote-bridge",
            "--protocol",
            &uniterm_proto::WIRE_PROTOCOL_VERSION.to_string(),
            &name,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&encode_frame(&ClientMessage::ListInfo))
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut reader = FrameDecoder::new();
    reader.push(output.stdout.strip_prefix(b"UNITERM-REMOTE/1\n").unwrap());
    assert!(
        matches!(reader.decode_server().unwrap(), Some(ServerMessage::SessionRenamed{name:id}) if id == name)
    );
    assert!(matches!(
        reader.decode_server().unwrap(),
        Some(ServerMessage::Info { panes: 1, .. })
    ));
    assert!(matches!(
        reader.decode_server().unwrap(),
        Some(ServerMessage::Detached)
    ));
    assert!(reader.decode_server().unwrap().is_none());
}

#[test]
fn simultaneous_explicit_creates_report_a_single_winner() {
    let root = common::isolate_state();
    let name = common::unique_workspace_name();
    let invoke = |verb: &str| {
        let mut process = Command::new(env!("CARGO_BIN_EXE_ut"));
        process
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_STATE_HOME", &root);
        if verb == "new" {
            process.args([verb, "-d", &name]);
        } else {
            process.args([verb, &name]);
        }
        process
    };
    let barrier = std::sync::Barrier::new(4);
    let results = std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for _ in 0..4 {
            workers.push(scope.spawn(|| {
                barrier.wait();
                invoke("new").output().unwrap()
            }));
        }
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    std::env::set_var("XDG_RUNTIME_DIR", root.join("runtime"));
    let mut viewer = uniterm_server::windows::connect(&name).unwrap();
    viewer
        .write_all(&encode_frame(&ClientMessage::Attach {
            term: "xterm-256color".into(),
            cols: 80,
            rows: 24,
        }))
        .unwrap();
    // Keep the old attachment briefly to force restart to encounter its drain.
    let stop = invoke("kill").output().unwrap();
    let disconnect = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(viewer);
    });
    let restart = invoke("new").output().unwrap();
    disconnect.join().unwrap();
    if restart.status.success() {
        assert!(invoke("kill").status().unwrap().success());
    }
    assert!(
        restart.status.success(),
        "immediate restart failed: {restart:?}"
    );
    assert!(
        stop.status.success(),
        "stop failed: {}; create responses: {results:?}",
        String::from_utf8_lossy(&stop.stderr),
    );
    assert_eq!(results.iter().filter(|r| r.status.success()).count(), 1);
    for rejected in results.iter().filter(|r| !r.status.success()) {
        assert!(
            String::from_utf8_lossy(&rejected.stderr).contains("already running"),
            "{rejected:?}"
        );
    }
}

#[test]
fn failed_detached_candidate_exits_before_the_launch_deadline() {
    let root = common::isolate_state();
    let name = common::unique_workspace_name();
    let blocked = root.join(&name);
    std::fs::write(&blocked, b"not a catalog directory").unwrap();
    let start = std::time::Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_ut"))
        .args(["new", "-d", &name])
        .env("XDG_RUNTIME_DIR", blocked)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_STATE_HOME", root)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        start.elapsed() < std::time::Duration::from_secs(8),
        "{out:?}"
    );
}

#[test]
fn partial_native_catalog_returns_failure_while_ls_still_lists_live_workspaces() {
    use std::fs::{self, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::{Duration, Instant};

    let root = common::isolate_state();
    let name = common::unique_workspace_name();
    let runtime = root.join(&name);
    let ut = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ut"));
        cmd.env("UNITERM_WINDOWS_RUNTIME_DIR", &runtime)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("XDG_STATE_HOME", &root)
            .env("XDG_CONFIG_HOME", root.join("config"));
        cmd
    };
    struct Server(std::process::Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _server = Server(ut().args(["serve", &name, "cmd.exe"]).spawn().unwrap());
    let directory = runtime.join("uniterm").join("workspaces");
    let until = Instant::now() + Duration::from_secs(10);
    let live = loop {
        if let Some(entry) = fs::read_dir(&directory)
            .ok()
            .and_then(|mut entries| entries.next())
        {
            break entry.unwrap().file_name().into_string().unwrap();
        }
        assert!(
            Instant::now() < until,
            "Workspace failed to publish its catalog entry"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let before = ut().arg("machine-catalog").output().unwrap();
    assert!(before.status.success() && String::from_utf8_lossy(&before.stdout).contains(&name));

    // A valid published name whose pipe vanished while its publisher still
    // holds the entry cannot safely be declared stopped.
    let (prefix, _) = live.rsplit_once('-').unwrap();
    let stale_path = directory.join(format!("{prefix}-62757379")); // hex for "busy"
    let locked = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(&stale_path)
        .unwrap();
    let partial = ut().arg("machine-catalog").output().unwrap();
    assert!(!partial.status.success());
    assert!(partial.stdout.is_empty());
    let best_effort = ut().args(["ls", "--json"]).output().unwrap();
    assert!(
        best_effort.status.success()
            && String::from_utf8_lossy(&best_effort.stdout).contains(&name)
    );

    // Once the entry can be proved orphaned, discovery is authoritative again.
    drop(locked);
    let after = ut().arg("machine-catalog").output().unwrap();
    assert!(after.status.success());
    assert_eq!(after.stdout, before.stdout);
    assert!(!stale_path.exists());
}
