//! Today timeline commands and event stream.

use crate::{control_mutation, project_socket, prompt_text, terminal_safe};
use std::path::Path;
use uniterm_proto::{ControlCommand, ControlResult};

pub(super) fn command(args: &[String]) -> i32 {
    let (socket, args) = match project_socket(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("uniterm today: {error}");
            return 2;
        }
    };

    match args.first().map(String::as_str) {
        None => control_mutation(&socket, ControlCommand::TimelineOpen, false),
        Some("open") if args.len() == 1 => {
            control_mutation(&socket, ControlCommand::TimelineOpen, false)
        }
        Some("watch") => watch(&socket, &args),
        Some("manager") => manager(&socket, &args),
        Some("prompt") if args.len() == 4 && args[3] == "--retain" => prompt(&socket, &args),
        Some("resume") if args.len() == 2 => resume(&socket, &args),
        Some("note") if args.len() >= 3 => note(&socket, &args),
        Some("focus") if args.len() == 3 => focus(&socket, &args),
        Some("list") => list(&socket, &args),
        _ => {
            eprintln!("usage: ut today [open|list [DATE] [--filter TEXT] [--json] [--before SEQ]|note PROJECT TEXT|focus PANE INVOCATION|resume SEQ|watch [--after SEQ]|manager PROVIDER PROJECT [--manage] [--background]|prompt PANE TEXT --retain] [-w Workspace]");
            2
        }
    }
}

fn watch(socket: &Path, args: &[String]) -> i32 {
    let after = if args.len() == 1 {
        0
    } else if args.len() == 3 && args[1] == "--after" {
        match args[2].parse() {
            Ok(n) => n,
            Err(_) => return 2,
        }
    } else {
        eprintln!("usage: ut today watch [--after SEQUENCE]");
        return 2;
    };
    match watch_today(socket, after) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("uniterm today watch: {e}");
            1
        }
    }
}

fn manager(socket: &Path, args: &[String]) -> i32 {
    if args.len() < 3
        || args
            .iter()
            .skip(3)
            .any(|a| a != "--manage" && a != "--background")
    {
        eprintln!("usage: ut today manager PROVIDER PROJECT_ID [--manage] [--background]\nShares Project paths, session IDs and activity metadata with the chosen provider. --manage also grants normal Workspace control and private content access.");
        return 2;
    }
    let Ok(project) = args[2].parse::<u64>() else {
        return 2;
    };
    control_mutation(
        socket,
        ControlCommand::TimelineManager {
            agent: args[1].clone(),
            project: uniterm_core::ProjectId(project),
            manage: args.iter().any(|a| a == "--manage"),
            background: args.iter().any(|a| a == "--background"),
        },
        true,
    )
}

fn prompt(socket: &Path, args: &[String]) -> i32 {
    let Ok(pane) = args[1].parse::<u64>() else {
        return 2;
    };
    control_mutation(
        socket,
        ControlCommand::TimelinePrompt {
            pane: uniterm_core::PaneId(pane),
            text: match prompt_text(&args[2]) {
                Ok(text) => text,
                Err(e) => {
                    eprintln!("uniterm today prompt: {e}");
                    return 1;
                }
            },
        },
        true,
    )
}

fn resume(socket: &Path, args: &[String]) -> i32 {
    let Ok(sequence) = args[1].parse::<u64>() else {
        return 2;
    };
    control_mutation(socket, ControlCommand::TimelineResume { sequence }, true)
}

fn note(socket: &Path, args: &[String]) -> i32 {
    let Ok(project) = args[1].parse::<u64>() else {
        eprintln!("uniterm today note: PROJECT must be an id from ut project list");
        return 2;
    };
    control_mutation(
        socket,
        ControlCommand::TimelineNote {
            project: uniterm_core::ProjectId(project),
            pane: None,
            text: args[2..].join(" "),
        },
        true,
    )
}

fn focus(socket: &Path, args: &[String]) -> i32 {
    let (Ok(pane), Ok(invocation)) = (args[1].parse::<u64>(), args[2].parse::<u64>()) else {
        eprintln!("uniterm today focus: expected PANE INVOCATION");
        return 2;
    };
    control_mutation(
        socket,
        ControlCommand::TimelineFocus {
            pane: uniterm_core::PaneId(pane),
            invocation,
        },
        false,
    )
}

fn list(socket: &Path, args: &[String]) -> i32 {
    let mut date = "today".to_string();
    let mut filter = String::new();
    let mut before = None;
    let mut json = false;
    let mut arguments = args.iter().skip(1);
    while let Some(arg) = arguments.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--filter" => {
                filter = arguments.next().cloned().unwrap_or_default();
            }
            "--before" => {
                before = arguments.next().and_then(|v| v.parse().ok());
                if before.is_none() {
                    eprintln!("--before requires a sequence");
                    return 2;
                }
            }
            value if !value.starts_with('-') && date == "today" => date = value.into(),
            _ => {
                eprintln!("usage: ut today list [YYYY-MM-DD] [--json] [--before SEQUENCE]");
                return 2;
            }
        }
    }
    match uniterm_client::control_request(
        socket,
        ControlCommand::TimelineQuery {
            date,
            filter,
            before,
        },
    ) {
        Ok(response) => {
            if let Some(ControlResult::Timeline { day }) = response.result {
                if json {
                    println!("{}", serde_json::to_string(&day).unwrap());
                } else {
                    println!(
                        "{} {} | local metadata | through event {}",
                        day.date, day.timezone, day.current_sequence
                    );
                    for entry in day.entries {
                        println!(
                            "#{}  {}  {}  {}  session={}",
                            entry.sequence,
                            terminal_safe(&entry.context.project_name),
                            terminal_safe(&entry.provider),
                            terminal_safe(&entry.summary),
                            terminal_safe(entry.session_id.as_deref().unwrap_or_default())
                        );
                    }
                    if let Some(before) = day.next_before {
                        println!("More history: --before {before}");
                    }
                }
                return 0;
            }
            eprintln!(
                "uniterm today: {}",
                response
                    .error
                    .map_or_else(|| "unexpected response".into(), |e| e.message)
            );
        }
        Err(error) => eprintln!("uniterm today: {error}"),
    }
    1
}

fn watch_today(socket: &std::path::Path, after_sequence: u64) -> std::io::Result<()> {
    use std::io::{BufRead, Read, Write};
    let workspace = socket
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| std::io::Error::other("invalid Workspace socket"))?;
    let mut stream =
        std::os::unix::net::UnixStream::connect(socket.with_extension("control.sock"))?;
    let request = uniterm_proto::ControlRequest {
        version: uniterm_proto::CONTROL_API_VERSION,
        id: 1,
        workspace: workspace.into(),
        command: uniterm_proto::ControlCommand::Subscribe { after_sequence },
    };
    writeln!(stream, "{}", serde_json::to_string(&request)?)?;
    let mut reader = std::io::BufReader::new(stream);
    loop {
        let mut line = Vec::new();
        // A corrupt peer must not grow the monitor without a bound.
        reader
            .by_ref()
            .take(u64::from(uniterm_proto::CONTROL_MAX_FRAME_BYTES) + 1)
            .read_until(b'\n', &mut line)?;
        if line.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "stream closed; reconnect after the last event sequence",
            ));
        }
        if line.len() > uniterm_proto::CONTROL_MAX_FRAME_BYTES as usize || !line.ends_with(b"\n") {
            return Err(std::io::Error::other("invalid control frame"));
        }
        let frame: uniterm_proto::ControlFrame = serde_json::from_slice(&line)?;
        if let uniterm_proto::ControlFrame::Response(response) = &frame {
            if let Some(error) = &response.error {
                return Err(std::io::Error::other(error.message.clone()));
            }
        }
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&line)?;
        stdout.flush()?;
        if matches!(frame, uniterm_proto::ControlFrame::StreamError(_)) {
            return Err(std::io::Error::other(
                "subscription failed; inspect the stream error",
            ));
        }
    }
}
