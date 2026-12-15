//! Windows front door. A named pipe carries Uniterm frames to the native
//! ConPTY server. WSL commands run the distro's own client on its terminal.
mod terminal;

use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::process::Command;
use std::time::{Duration, Instant};
use uniterm_proto::{
    encode_frame, validate_workspace_name, ClientMessage, FrameDecoder, ServerMessage,
    WIRE_PROTOCOL_VERSION,
};
use uniterm_server::windows::{self, Pipe};

const HELP: &str = "Uniterm for Windows
  ut [WORKSPACE]                      open or create a native PowerShell workspace
  ut new [-d] [WORKSPACE]             create a workspace, optionally detached
  ut attach [WORKSPACE]               attach to a running workspace
  ut pane read 1 [-w WORKSPACE]        read native terminal output
  ut pane send 1 TEXT [-w WORKSPACE]   send literal text to the native shell
  ut pane submit 1 [-w WORKSPACE]      send Enter
  ut --completions bash               print native Git Bash completion
  ut ls [--json]                      list this Windows user's live workspaces
  ut kill WORKSPACE                   stop a workspace
  ut serve [WORKSPACE] [SHELL]        run a native workspace in the foreground
  ut wsl [--distribution NAME] [ARGS] run the Linux Uniterm CLI in WSL
  Ctrl-A then d                       detach, keeping the shell and its jobs running";

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn workspace(args: &[String]) -> io::Result<&str> {
    let name = match args {
        [] => "default",
        [name] => name,
        _ => return Err(invalid("expected one workspace name")),
    };
    validate_workspace_name(name).map_err(|e| invalid(e.to_string()))?;
    Ok(name)
}

fn open(name: &str, create: bool, require_new: bool) -> io::Result<Pipe> {
    let already_running =
        || io::Error::new(io::ErrorKind::AlreadyExists, "workspace already running");
    let timeout = Duration::from_secs(15);
    let connected = if create {
        windows::wait_for_existing(name, timeout)
    } else {
        windows::connect(name)
    };
    match connected {
        Ok(_) if require_new => return Err(already_running()),
        Ok(pipe) => return Ok(pipe),
        Err(error) if create && error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let child = windows::DetachedServer::start(name)?;
    let ready = windows::wait_for_launch(name, timeout, &child, require_new).and_then(|pipe| {
        // Both creators may initially observe a missing pipe. Its owner, not
        // the pathname becoming reachable, establishes which candidate won.
        if require_new && pipe.server_pid()? != child.id() {
            return Err(already_running());
        }
        Ok(pipe)
    });
    match ready {
        Ok(pipe) => Ok(pipe),
        Err(error) => {
            // Reap only the candidate this invocation launched.
            child.stop();
            if error.kind() == io::ErrorKind::AlreadyExists {
                return Err(error);
            }
            Err(io::Error::new(error.kind(), format!("workspace '{name}' did not become ready: {error}. Run 'ut serve {name}' for startup diagnostics")))
        }
    }
}

fn bridge(args: &[String], check: bool) -> io::Result<()> {
    let [flag, version, names @ ..] = args else {
        return Err(invalid("expected --protocol VERSION"));
    };
    if flag != "--protocol" || version.parse::<u32>() != Ok(WIRE_PROTOCOL_VERSION) {
        return Err(invalid(format!("wire protocol mismatch; install matching Uniterm builds (Windows protocol {WIRE_PROTOCOL_VERSION})")));
    }
    if check {
        if !names.is_empty() {
            return Err(invalid("unexpected arguments"));
        }
        return writeln!(
            io::stdout().lock(),
            "uniterm remote protocol {WIRE_PROTOCOL_VERSION}"
        );
    }
    let (names, require_new) = match names {
        [_, flag] if flag == "--new-only" => (&names[..1], true),
        _ => (names, false),
    };
    let name = workspace(names)?;
    let mut server = open(name, true, require_new)?;
    let mut output = io::stdout().lock();
    output.write_all(b"UNITERM-REMOTE/1\n")?;
    output.write_all(&encode_frame(&ServerMessage::SessionRenamed {
        name: name.to_owned(),
    }))?;
    output.flush()?;
    let mut upload = server.try_clone()?;
    std::thread::spawn(move || {
        // A named pipe has no write-half shutdown. Queue an ordered detach
        // after the last upload and drain the server through its final reply.
        let _ = copy(io::stdin().lock(), &mut upload);
        let _ = upload.write_all(&encode_frame(&ClientMessage::Detach));
    });
    copy(&mut server, output)
}

fn copy(mut from: impl Read, mut to: impl Write) -> io::Result<()> {
    let mut bytes = [0; 16384];
    loop {
        let n = match from.read(&mut bytes) {
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if n == 0 {
            return Ok(());
        }
        to.write_all(&bytes[..n])?;
        to.flush()?;
    }
}

fn wsl(args: &[String]) -> io::Result<i32> {
    let system =
        std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("SystemRoot is unset"))?;
    let mut command = Command::new(std::path::Path::new(&system).join("System32/wsl.exe"));
    let rest = match args {
        [option, distro, rest @ ..] if option == "--distribution" || option == "-d" => {
            if distro.is_empty() || distro.starts_with('-') {
                return Err(invalid("invalid WSL distribution name"));
            }
            command.args(["--distribution", distro]);
            rest
        }
        [option] if option == "--distribution" || option == "-d" => {
            return Err(invalid("missing WSL distribution name"))
        }
        _ => args,
    };
    // The script is constant. Every user argument travels as a separate
    // positional parameter, including spaces, quotes and shell metacharacters.
    let status = command
        .args([
            "--exec",
            "sh",
            "-c",
            r#"if command -v ut >/dev/null 2>&1; then exec ut "$@"; fi
if [ -x "$HOME/.local/bin/ut" ]; then exec "$HOME/.local/bin/ut" "$@"; fi
echo 'Install Uniterm in this WSL distribution first.' >&2; exit 127"#,
            "ut",
        ])
        .args(rest)
        .status()
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("could not launch Windows Subsystem for Linux: {error}"),
            )
        })?;
    Ok(status.code().unwrap_or(1))
}

fn pane(args: &[String]) -> io::Result<()> {
    let mut args = args.to_vec();
    let mut name = std::env::var("UNITERM_WINDOWS_WORKSPACE").unwrap_or_else(|_| "default".into());
    let required = if args
        .first()
        .is_some_and(|arg| matches!(arg.as_str(), "send" | "send-keys"))
    {
        3
    } else {
        2
    };
    if let Some(at) = args
        .iter()
        .enumerate()
        .skip(required)
        .find_map(|(i, arg)| matches!(arg.as_str(), "-w" | "--workspace").then_some(i))
    {
        name = args
            .get(at + 1)
            .ok_or_else(|| invalid("missing workspace name"))?
            .clone();
        args.drain(at..=at + 1);
    }
    validate_workspace_name(&name).map_err(|error| invalid(error.to_string()))?;
    let [verb, target, rest @ ..] = args.as_slice() else {
        return Err(invalid("expected pane read|send|submit PANE"));
    };
    let id = if target == "current" && std::env::var_os("UNITERM_WINDOWS_WORKSPACE").is_some() {
        1
    } else {
        target
            .parse()
            .map_err(|_| invalid("expected a numeric pane id"))?
    };
    let target = uniterm_proto::PaneId(id);
    let mut json = false;
    let request = match verb.as_str() {
        "read" => {
            let mut lines = 200;
            let mut options = rest.iter();
            while let Some(option) = options.next() {
                match option.as_str() {
                    "--lines" => {
                        lines = options
                            .next()
                            .and_then(|x| x.parse().ok())
                            .ok_or_else(|| invalid("expected --lines COUNT"))?
                    }
                    "--json" => json = true,
                    _ => return Err(invalid("expected pane read PANE [--lines COUNT] [--json]")),
                }
            }
            ClientMessage::PaneRead {
                pane: target,
                lines,
            }
        }
        "send" | "send-keys" if rest.len() == 1 => ClientMessage::PaneSend {
            pane: target,
            bytes: rest[0].as_bytes().to_vec(),
        },
        "submit" if rest.is_empty() => ClientMessage::PaneSend {
            pane: target,
            bytes: vec![b'\r'],
        },
        _ => {
            return Err(invalid(
                "expected pane read PANE, pane send PANE TEXT, or pane submit PANE",
            ))
        }
    };
    let mut server = open(&name, false, false)?;
    server.set_deadline(Some(Instant::now() + Duration::from_millis(800)));
    server.write_all(&encode_frame(&request))?;
    receive(server, |message| {
        match message {
            ServerMessage::PaneOutput {
                pane,
                found: true,
                text,
                truncated,
            } if pane == target => {
                if json {
                    writeln!(
                        io::stdout().lock(),
                        "{}",
                        serde_json::json!({"pane":id,"text":text,"truncated":truncated})
                    )?;
                } else {
                    writeln!(io::stdout().lock(), "{text}")?;
                }
            }
            ServerMessage::PaneSent {
                pane,
                found: true,
                accepted: true,
            } if pane == target => {}
            ServerMessage::PaneSent {
                found: true,
                accepted: false,
                ..
            } => return Err(io::Error::other("native input queue full")),
            _ => return Err(io::Error::other("pane unavailable")),
        }
        Ok(true)
    })
}

fn command(args: &[String]) -> io::Result<i32> {
    let (verb, rest) = args
        .split_first()
        .map_or(("", &[][..]), |(first, rest)| (first.as_str(), rest));
    match verb {
        "--help" | "-h" | "help" => writeln!(io::stdout().lock(), "{HELP}")?,
        "--version" | "-V" => writeln!(
            io::stdout().lock(),
            "uniterm {}",
            uniterm_proto::BUILD_VERSION
        )?,
        "--completions" if rest == ["bash"] => {
            let mut out = io::stdout().lock();
            out.write_all(include_bytes!("../../../../completions/uniterm.bash"))?;
            writeln!(
                out,
                "complete -F _uniterm_complete_windows ut uniterm ut.exe uniterm.exe"
            )?;
        }
        "--completion-candidates" if matches!(rest, [kind] if kind == "workspaces" || kind == "sockets") =>
        {
            let mut out = io::stdout().lock();
            for name in windows::workspace_name_hints()? {
                writeln!(out, "{name}")?;
            }
        }
        "wsl" => return wsl(rest),
        "pane" => pane(rest)?,
        "remote-check" | "remote-bridge" => bridge(rest, verb == "remote-check")?,
        "--serve-detached" => match windows::serve(workspace(rest)?, None) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Ok(windows_sys::Win32::Foundation::ERROR_ALREADY_EXISTS as i32)
            }
            result => result?,
        },
        "serve" => {
            let (names, shell) = match rest {
                [name, shell] => (std::slice::from_ref(name), Some(OsStr::new(shell))),
                _ => (rest, None),
            };
            windows::serve(workspace(names)?, shell)?;
        }
        "ls" | "list" | "machine-catalog" => {
            let mut output = io::stdout().lock();
            if verb == "machine-catalog" {
                if !rest.is_empty() {
                    return Err(invalid("expected machine-catalog without arguments"));
                }
                let rows = windows::list_projects()?;
                let mut details_budget = 512usize * 1024;
                let mut entries = Vec::with_capacity(rows.len());
                for (row, project) in rows {
                    let mut entry = serde_json::to_value(row)?;
                    let size = serde_json::to_vec(&project)?.len() + 1;
                    details_budget = details_budget.checked_sub(size).ok_or_else(|| {
                        io::Error::other("incomplete Windows Workspace discovery: project descriptions exceed catalog budget")
                    })?;
                    entry["project_list"] = serde_json::json!([project]);
                    entries.push(entry);
                }
                writeln!(
                    output,
                    "{}",
                    serde_json::json!({"protocol":WIRE_PROTOCOL_VERSION,"workspaces":entries})
                )?;
            } else if rest == ["--json"] {
                writeln!(
                    output,
                    "{}",
                    serde_json::json!({"workspaces":windows::list_workspaces()?})
                )?;
            } else if rest.is_empty() {
                for row in windows::list_workspaces()? {
                    writeln!(
                        output,
                        "{} ({} tabs, {} panes)",
                        row.name, row.windows, row.panes
                    )?;
                }
            } else {
                return Err(invalid("expected ls [--json]"));
            }
        }
        "kill" => {
            if rest.len() != 1 {
                return Err(invalid("kill requires an explicit workspace name"));
            }
            let mut server = open(workspace(rest)?, false, false)?;
            server.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
            server.write_all(&encode_frame(&ClientMessage::KillServer))?;
            // Observe the server's acknowledgement before reporting success.
            receive(server, |message| {
                Ok(matches!(message, ServerMessage::Exited))
            })?;
        }
        "new" | "new-session" | "new-workspace" => {
            let (detach, names) = match rest {
                [flag, names @ ..] if flag == "-d" || flag == "--detach" => (true, names),
                _ => (false, rest),
            };
            let pipe = open(workspace(names)?, true, true)?;
            if !detach {
                terminal::attach(pipe)?;
            }
        }
        "attach" | "att" | "a" => terminal::attach(open(workspace(rest)?, false, false)?)?,
        "inbox" | "agent" | "project" | "machine" | "servers" | "settings" | "workspace"
        | "update" | "task" | "workflow" | "relay" => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("'{verb}' is unavailable on the native Windows host; see ut --help"),
            ));
        }
        "" if std::env::var_os("UNITERM_WINDOWS_WORKSPACE").is_some() => {
            return Err(invalid(
                "already inside a Windows workspace; specify the destination workspace",
            ))
        }
        option if option.starts_with('-') => return Err(invalid("unknown option; see ut --help")),
        _ => terminal::attach(open(workspace(args)?, true, false)?)?,
    }
    Ok(0)
}

fn receive(
    mut server: Pipe,
    mut message: impl FnMut(ServerMessage) -> io::Result<bool>,
) -> io::Result<()> {
    let mut bytes = [0; 16 * 1024];
    let mut decoder = FrameDecoder::new();
    loop {
        let n = server.read(&mut bytes)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "workspace disconnected",
            ));
        }
        decoder.push(&bytes[..n]);
        while let Some(frame) = decoder
            .decode_server()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))?
        {
            if message(frame)? {
                return Ok(());
            }
        }
    }
}

/// Dispatch from either executable, keeping diagnostics out of binary stdio.
pub fn run() -> i32 {
    match command(&std::env::args().skip(1).collect::<Vec<_>>()) {
        Ok(status) => status,
        Err(error) => {
            eprintln!("uniterm: {error}");
            if error.kind() == io::ErrorKind::InvalidInput {
                2
            } else {
                1
            }
        }
    }
}
