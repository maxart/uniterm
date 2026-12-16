//! S1 integration: click-drag text selection is always on.
//!
//! Dragging across pane text must yank it to the clipboard (an OSC 52 write
//! in the render ops) and return the pane to the live screen. With the
//! `freeze-on-select` setting the pane's screen must hold still from the
//! first drag until release while the application keeps printing.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, Instant};

use uniterm_core::Config;
use uniterm_proto::{encode_frame, ClientMessage, FrameDecoder, MouseKind, ServerMessage};
use uniterm_server::{Server, Terminal};

mod common;

use common::{isolate_state, unique_workspace_name};

fn temp_sock(tag: &str) -> std::path::PathBuf {
    let dir = common::socket_root().join(format!("uniterm-it-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{}.sock", unique_workspace_name()))
}

fn connect_when_ready(path: &std::path::Path) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        // bind creates the path before listen makes it connectable.
        match UnixStream::connect(path) {
            Ok(stream) => return stream,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("server socket {} was not ready: {error}", path.display()),
        }
    }
}

// A slow client can receive the drag and release in different reads, with
// no screen clear between them. Replay every frame, including the attach,
// so an earlier copy indicator cannot be mistaken for a visible one.
struct View {
    decoder: FrameDecoder,
    screen: Terminal,
}

impl View {
    fn attach(stream: &mut UnixStream) -> Self {
        stream
            .write_all(&encode_frame(&ClientMessage::Attach {
                term: "xterm-256color".into(),
                cols: 80,
                rows: 24,
            }))
            .unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut view = Self {
            decoder: FrameDecoder::new(),
            screen: Terminal::new(80, 24),
        };
        view.until(stream, 3, "pane text", |_, screen| {
            screen.contains("HELLOWORLD")
        });
        view
    }

    fn until(
        &mut self,
        stream: &mut UnixStream,
        secs: u64,
        expected: &str,
        pred: impl Fn(&str, &str) -> bool,
    ) -> String {
        let mut rendered = String::new();
        let mut buf = [0u8; 16384];
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    self.decoder.push(&buf[..n]);
                    while let Some(msg) = self.decoder.decode::<ServerMessage>().unwrap() {
                        if let ServerMessage::RenderOps(ops) = msg {
                            self.screen.feed(&ops);
                            rendered.push_str(&String::from_utf8_lossy(&ops));
                        }
                    }
                    let visible = self.screen.dump_text();
                    if pred(&rendered, &visible) {
                        return visible;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => panic!("client read failed: {e}"),
            }
        }
        panic!(
            "missing {expected}, received {} bytes, screen:\n{}",
            rendered.len(),
            self.screen.dump_text()
        );
    }
}

/// Run the freeze scenario: press and drag over "HELLOWORLD", let the pane's
/// program print forty lines (proved consumed by the OSC 52 it emits after
/// them), drag again, and return the visible text of the copy-mode frame
/// painted for that second drag. Releasing then yanks and resumes live output.
fn select_while_output_scrolls(tag: &str, freeze_on_select: bool) -> String {
    isolate_state();
    let sock = temp_sock(tag);
    let sock_srv = sock.clone();
    let go = common::temp_dir(tag).join("go");
    let script = format!(
        "printf 'HELLOWORLD\\n'; while [ ! -e {} ]; do sleep 0.05; done; \
         i=1; while [ $i -le 40 ]; do echo line$i; i=$((i+1)); done; \
         printf '\\033]52;c;RE9ORQ==\\007'; sleep 5",
        go.display()
    );
    let server = thread::spawn(move || {
        let (mut s, mut poll) =
            Server::bind(&sock_srv, "/bin/sh", &["-c", &script], 80, 24).unwrap();
        s.set_config(Config {
            sidebar: false,
            freeze_on_select,
            ..Config::default()
        });
        let _ = s.run(&mut poll);
    });

    let mut stream = connect_when_ready(&sock);
    let mut view = View::attach(&mut stream);

    for (x, kind) in [(1, MouseKind::Click), (3, MouseKind::Drag)] {
        stream
            .write_all(&encode_frame(&ClientMessage::Mouse { x, y: 2, kind }))
            .unwrap();
    }
    view.until(&mut stream, 3, "copy mode", |_, screen| {
        screen.contains("[COPY")
    });

    // Release the program: forty lines, then a clipboard write that proves
    // the server parsed everything before it.
    std::fs::write(&go, b"").unwrap();
    view.until(&mut stream, 5, "program output", |ops, _| {
        ops.contains("]52;c;RE9ORQ==")
    });

    stream
        .write_all(&encode_frame(&ClientMessage::Mouse {
            x: 5,
            y: 2,
            kind: MouseKind::Drag,
        }))
        .unwrap();
    let frame = view.until(&mut stream, 3, "second drag", |ops, screen| {
        ops.contains("[COPY") && screen.contains("[COPY")
    });

    stream
        .write_all(&encode_frame(&ClientMessage::Mouse {
            x: 5,
            y: 2,
            kind: MouseKind::Release,
        }))
        .unwrap();
    view.until(
        &mut stream,
        3,
        "HELLO yank and live output",
        |ops, screen| {
            ops.contains("]52;c;SEVMTE8=") && !screen.contains("[COPY") && screen.contains("line40")
        },
    );

    let _ = server.join();
    frame
}

#[test]
fn freeze_on_select_holds_the_pane_while_output_scrolls() {
    let frame = select_while_output_scrolls("freeze", true);
    assert!(frame.contains("HELLOWORLD"), "{frame:?}");
    assert!(
        !frame.contains("line"),
        "output reached the frozen selection: {frame:?}"
    );
}

#[test]
fn selection_without_freeze_on_select_shows_output_written_under_it() {
    let frame = select_while_output_scrolls("nofreeze", false);
    assert!(frame.contains("HELLOWORLD"), "{frame:?}");
    assert!(
        frame.contains("line1"),
        "the default logical viewport hid an in-place write: {frame:?}"
    );
}

#[test]
fn drag_selects_text_and_yanks_to_clipboard() {
    isolate_state();
    let sock = temp_sock("selection");
    let sock_srv = sock.clone();
    let server = thread::spawn(move || {
        let (mut s, mut poll) = Server::bind(
            &sock_srv,
            "/bin/sh",
            &["-c", "printf HELLOWORLD; sleep 5"],
            80,
            24,
        )
        .unwrap();
        s.set_config(Config {
            sidebar: false,
            ..Config::default()
        });
        let _ = s.run(&mut poll);
    });

    let mut stream = connect_when_ready(&sock);
    let mut view = View::attach(&mut stream);

    // The top bar owns row 1, so press on the 'H' at screen cell (1,2), drag
    // to the second 'O', and release. "HELLO" is yanked as OSC 52.
    let original = view.screen.grid().get(0, 1);
    for (x, kind) in [(1, MouseKind::Click), (3, MouseKind::Drag)] {
        stream
            .write_all(&encode_frame(&ClientMessage::Mouse { x, y: 2, kind }))
            .unwrap();
    }
    view.until(&mut stream, 3, "copy mode", |_, screen| {
        screen.contains("[COPY")
    });
    assert_ne!(view.screen.grid().get(0, 1), original);
    for kind in [MouseKind::Drag, MouseKind::Release] {
        stream
            .write_all(&encode_frame(&ClientMessage::Mouse { x: 5, y: 2, kind }))
            .unwrap();
    }
    view.until(&mut stream, 3, "HELLO yank and live pane", |ops, screen| {
        ops.contains("]52;c;SEVMTE8=") && !screen.contains("[COPY") && screen.contains("HELLOWORLD")
    });
    assert_eq!(view.screen.grid().get(0, 1), original);

    let _ = server.join();
}
