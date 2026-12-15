//! Exercise a real Windows console, IOCP pipe, bounded idle and final output.
#![cfg(windows)]

mod common;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;
use uniterm_proto::{encode_frame, ClientMessage, FrameDecoder, PaneId, ServerMessage};
use uniterm_server::windows::{connect, list_workspaces, serve, wait_for_server, Pipe};
use uniterm_server::Terminal;

// Both in-process servers share the process-wide runtime directory. A strict
// catalog test must not race teardown of an unrelated fixture in that namespace.
static NATIVE_WORKSPACES: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn reader(mut pipe: Pipe) -> Receiver<ServerMessage> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut decoder = FrameDecoder::new();
        let mut buf = [0; 4096];
        while let Ok(n) = pipe.read(&mut buf) {
            if n == 0 {
                break;
            }
            decoder.push(&buf[..n]);
            while let Some(msg) = decoder.decode_server().unwrap() {
                let last = matches!(msg, ServerMessage::Exited | ServerMessage::Detached);
                if tx.send(msg).is_err() || last {
                    return;
                }
            }
        }
    });
    rx
}
fn send(pipe: &mut Pipe, msg: ClientMessage) {
    pipe.write_all(&encode_frame(&msg)).unwrap();
}
fn paint_until(rx: &Receiver<ServerMessage>, host: &mut Terminal, text: &str) {
    for _ in 0..1000 {
        let message = rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|err| {
                panic!(
                    "expected console output {text:?} ({err}), last screen {:?}",
                    host.dump_text()
                )
            });
        if let ServerMessage::RenderOps(bytes) = message {
            host.feed(&bytes);
            if host.dump_text().contains(text) {
                return;
            }
        }
    }
    panic!("expected native console output {text:?}");
}

fn expect_viewport(rx: &Receiver<ServerMessage>, cols: u16, rows: u16) {
    // The fresh Workspace is empty below the shell's first few lines.
    // Its baseline positions every row and erases exactly the grid width.
    let bottom = format!("\x1b[{rows};1H\x1b[{cols}X");
    let beyond = format!("\x1b[{};1H", rows + 1);
    loop {
        if let ServerMessage::RenderOps(bytes) = rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            if bytes.starts_with(b"\x1b[2J") {
                let frame = String::from_utf8_lossy(&bytes);
                if frame.contains(&bottom) && !frame.contains(&beyond) {
                    return;
                }
            }
        }
    }
}

#[test]
fn conpty_workspace_preserves_windows_process_and_drains_last_output() {
    let _runtime = NATIVE_WORKSPACES.lock().unwrap_or_else(|e| e.into_inner());
    let state = common::isolate_state();
    std::env::set_var("XDG_RUNTIME_DIR", state.join("runtime"));
    let name = common::unique_workspace_name();
    let worker_name = name.clone();
    let worker =
        std::thread::spawn(move || serve(&worker_name, Some(OsStr::new("cmd.exe"))).unwrap());
    let mut pipe = wait_for_server(&name, Duration::from_secs(10)).unwrap();
    assert_eq!(pipe.server_pid().unwrap(), std::process::id());
    pipe.set_deadline(Some(std::time::Instant::now()));
    assert_eq!(
        pipe.write_all(&encode_frame(&ClientMessage::ListInfo))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::TimedOut
    );
    pipe.set_deadline(None);
    let duplicate_name = name.clone();
    let (duplicate, result) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = duplicate.send(serve(&duplicate_name, Some(OsStr::new("cmd.exe"))));
    });
    assert!(result
        .recv_timeout(Duration::from_secs(3))
        .expect("duplicate server failed to reject the claimed name")
        .is_err());
    let events = reader(pipe.try_clone().unwrap());
    let project = uniterm_server::windows::project(&name).unwrap();
    assert_eq!(
        std::path::Path::new(&project.root),
        std::env::current_dir().unwrap()
    );
    send(&mut pipe, ClientMessage::ListInfo);
    assert!(matches!(
        events.recv_timeout(Duration::from_secs(5)).unwrap(),
        ServerMessage::Info {
            windows: 1,
            panes: 1
        }
    ));
    assert!(list_workspaces()
        .unwrap()
        .iter()
        .any(|w| w.name == name && w.running));
    // A single server keeps one listening instance. Simultaneous discovery
    // must wait for it to accept each connection without losing the Project.
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|clients| {
        for _ in 0..8 {
            clients.spawn(|| {
                barrier.wait();
                assert!(uniterm_server::windows::list_projects()
                    .unwrap()
                    .iter()
                    .any(|(row, listed)| row.name == name && listed.root == project.root));
            });
        }
    });
    send(
        &mut pipe,
        ClientMessage::Attach {
            term: "xterm".into(),
            cols: 80,
            rows: 25,
        },
    );
    let mut host = Terminal::new(80, 25);
    // Split the marker across environment expansion so command echo cannot
    // satisfy the assertion. This variable belongs to the actual Windows cmd.
    send(
        &mut pipe,
        ClientMessage::Input(
            b"@echo off\rset UNITERM_NATIVE_SMOKE=Windows\recho %UNITERM_NATIVE_SMOKE%-ready\r"
                .to_vec(),
        ),
    );
    paint_until(&events, &mut host, "Windows-ready");
    for (command, expected) in [
        (uniterm_proto::Command::Servers, false),
        (uniterm_proto::Command::LocalMachine, true),
    ] {
        send(&mut pipe, ClientMessage::Command(command));
        loop {
            match events.recv_timeout(Duration::from_secs(5)).unwrap() {
                ServerMessage::MachineNavigation { local } => {
                    assert_eq!(local, expected);
                    break;
                }
                ServerMessage::RenderOps(bytes) => {
                    host.feed(&bytes);
                }
                _ => {}
            }
        }
    }
    // Both clients share the child console. The minimum on each axis can
    // come from different clients; removing one must restore the survivor.
    let mut second = connect(&name).unwrap();
    let second_events = reader(second.try_clone().unwrap());
    send(
        &mut second,
        ClientMessage::Attach {
            term: "xterm".into(),
            cols: 68,
            rows: 35,
        },
    );
    expect_viewport(&second_events, 68, 25);
    send(&mut second, ClientMessage::Detach);
    while !matches!(
        second_events.recv_timeout(Duration::from_secs(5)).unwrap(),
        ServerMessage::Detached
    ) {}
    expect_viewport(&events, 80, 25);
    send(&mut pipe, ClientMessage::Detach);
    loop {
        if matches!(
            events.recv_timeout(Duration::from_secs(5)).unwrap(),
            ServerMessage::Detached
        ) {
            break;
        }
    }
    drop(pipe);
    drop(events);
    let mut pipe = connect(&name).unwrap();
    let events = reader(pipe.try_clone().unwrap());
    send(
        &mut pipe,
        ClientMessage::Attach {
            term: "xterm".into(),
            cols: 90,
            rows: 28,
        },
    );
    let mut host = Terminal::new(90, 28);
    paint_until(&events, &mut host, "Windows-ready");
    send(
        &mut pipe,
        ClientMessage::Input(b"echo %UNITERM_NATIVE_SMOKE%-resized\x1b[13u".to_vec()),
    );
    paint_until(&events, &mut host, "Windows-resized");
    // Matching the command's output can precede cmd.exe finishing its prompt
    // writes through ConPTY. Establish a quiet baseline before testing the
    // no-op rather than attributing those real child bytes to a resize.
    let settle_by = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        assert!(
            std::time::Instant::now() < settle_by,
            "cmd.exe did not settle"
        );
        match events.recv_timeout(Duration::from_millis(150)) {
            Ok(ServerMessage::RenderOps(bytes)) => {
                host.feed(&bytes);
            }
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => break,
            Err(e) => panic!("native console disconnected: {e}"),
        }
    }
    // The size was already applied by Attach. Order a query after the no-op
    // so an observation of silence cannot precede the resize.
    send(&mut pipe, ClientMessage::Resize { cols: 90, rows: 28 });
    send(
        &mut pipe,
        ClientMessage::PaneRead {
            pane: PaneId(1),
            lines: 28,
        },
    );
    loop {
        if matches!(
            events.recv_timeout(Duration::from_secs(5)).unwrap(),
            ServerMessage::PaneOutput { found: true, .. }
        ) {
            break;
        }
    }
    assert!(matches!(
        events.recv_timeout(Duration::from_millis(250)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    send(
        &mut pipe,
        ClientMessage::Input(b"echo %UNITERM_NATIVE_SMOKE%-final & exit\r".to_vec()),
    );
    paint_until(&events, &mut host, "Windows-final");
    while !matches!(
        events.recv_timeout(Duration::from_secs(5)).unwrap(),
        ServerMessage::Exited
    ) {}
    drop(pipe);
    drop(events);
    worker.join().unwrap();
    assert!(connect(&name).is_err());
}

#[test]
#[ignore = "run by the native Windows shell as a child of the Workspace process"]
fn native_child_reports_its_pid() {
    // The test harness can run in the native console without an additional
    // installed runtime. Its own output proves the descendant actually ran.
    println!("\njob-child={}", std::process::id());
    std::io::stdout().flush().unwrap();
    std::thread::sleep(Duration::from_secs(90));
}

#[test]
fn stop_reaps_native_descendants_and_returns_only_the_exit_receipt() {
    let _runtime = NATIVE_WORKSPACES.lock().unwrap_or_else(|e| e.into_inner());
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };
    let state = common::isolate_state();
    std::env::set_var("XDG_RUNTIME_DIR", state.join("runtime"));
    let name = common::unique_workspace_name();
    let worker_name = name.clone();
    let worker =
        std::thread::spawn(move || serve(&worker_name, Some(OsStr::new("cmd.exe"))).unwrap());
    let mut pipe = wait_for_server(&name, Duration::from_secs(10)).unwrap();
    let events = reader(pipe.try_clone().unwrap());
    send(
        &mut pipe,
        ClientMessage::Attach {
            term: "xterm".into(),
            cols: 120,
            rows: 40,
        },
    );
    let mut view = Terminal::new(120, 40);
    let executable = std::env::current_exe().unwrap();
    let command = format!(
        "\"{}\" --ignored --exact native_child_reports_its_pid --nocapture\r",
        executable.display()
    );
    send(&mut pipe, ClientMessage::Input(command.into_bytes()));
    let pid = loop {
        if let ServerMessage::RenderOps(bytes) =
            events.recv_timeout(Duration::from_secs(15)).unwrap()
        {
            view.feed(&bytes);
            if let Some(pid) = view
                .dump_text()
                .lines()
                .find_map(|line| line.trim().strip_prefix("job-child=")?.parse::<u32>().ok())
            {
                break pid;
            }
        }
    };
    // SAFETY: query the wait state only. Holding the handle prevents PID reuse
    // from making an unrelated process satisfy the check.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    assert!(!process.is_null());
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    let mut stop = connect(&name).unwrap();
    let receipt = reader(stop.try_clone().unwrap());
    send(&mut stop, ClientMessage::KillServer);
    assert!(matches!(
        receipt.recv_timeout(Duration::from_secs(8)).unwrap(),
        ServerMessage::Exited
    ));
    drop(stop);
    while !matches!(
        events.recv_timeout(Duration::from_secs(5)).unwrap(),
        ServerMessage::Exited
    ) {}
    drop(pipe);
    worker.join().unwrap();
    assert_eq!(
        unsafe { WaitForSingleObject(process.as_raw_handle(), 1000) },
        WAIT_OBJECT_0
    );
}
