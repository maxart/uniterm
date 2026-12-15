//! Pane layout, input, output and metadata.

use crate::{
    control_mutation, paste_to_pane, project_socket, resolve_hierarchy_location,
    resolve_pane_target, send_keys, wait_timeout,
};
use std::path::Path;

pub(super) fn command(args: &[String]) -> i32 {
    let (socket, args) = match project_socket(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("uniterm pane: {error}");
            return 2;
        }
    };
    match args.first().map(String::as_str) {
        Some("list" | "ls") => list(&socket, &args),
        Some("stack") => stack(&socket, &args),
        Some("layout") => layout(&socket, &args),
        Some("move") => move_to_tab(&socket, &args),
        Some(action @ ("split" | "close")) => split_or_close(&socket, action, &args),
        Some("focus") => focus(&socket, &args),
        Some("read") => read(&socket, &args),
        Some("submit") => submit(&socket, &args),
        Some("send-keys" | "send" | "paste" | "prompt") => send(&socket, &args),
        Some("wait-output" | "wait") => wait_output(&socket, &args),
        Some("metadata") => metadata(&socket, &args),
        _ => {
            eprintln!("uniterm pane: usage: ut pane <list|focus|read|send-keys|paste|prompt|submit|split|move|close|wait-output|metadata> ... [-w Workspace]");
            2
        }
    }
}

fn list(socket: &Path, args: &[String]) -> i32 {
    if args[1..].iter().any(|arg| arg != "--json") {
        eprintln!("uniterm pane list: usage: ut pane list [-w Workspace] [--json]");
        return 2;
    }
    let json = args[1..].iter().any(|arg| arg == "--json");
    match uniterm_client::pane_list(socket) {
        Ok((workspace, panes)) if json => {
            let output = serde_json::json!({
                "workspace": workspace,
                "panes": panes,
            });
            match serde_json::to_string_pretty(&output) {
                Ok(output) => {
                    println!("{output}");
                    0
                }
                Err(error) => {
                    eprintln!("uniterm pane list: could not encode JSON: {error}");
                    1
                }
            }
        }
        Ok((workspace, panes)) => {
            println!("Workspace {workspace}");
            for pane in panes {
                let mark = if pane.active { '*' } else { ' ' };
                println!(
                    "{mark} {}\tProject {} ({})\t{} ({})\tPane {}",
                    pane.id.0,
                    pane.project_name,
                    pane.project.0,
                    pane.tab_name,
                    pane.tab,
                    pane.pane
                );
            }
            0
        }
        Err(error) => {
            eprintln!("uniterm pane list: {error}");
            1
        }
    }
}

fn stack(socket: &Path, args: &[String]) -> i32 {
    let pane = match resolve_pane_target(args.get(1).map(String::as_str)) {
        Ok(pane) => pane,
        Err(error) => {
            eprintln!("{error}");
            return 2;
        }
    };
    let parent = match args.get(2).map(String::as_str) {
        Some("none") => None,
        Some(value) => match resolve_pane_target(Some(value)) {
            Ok(pane) => Some(pane),
            Err(error) => {
                eprintln!("{error}");
                return 2;
            }
        },
        None => {
            eprintln!("usage: ut pane stack PANE PARENT_PANE|none");
            return 2;
        }
    };
    control_mutation(
        socket,
        uniterm_proto::ControlCommand::TabStack { pane, parent },
        false,
    )
}

fn layout(socket: &Path, args: &[String]) -> i32 {
    let pane = match resolve_pane_target(args.get(1).map(String::as_str)) {
        Ok(pane) => pane,
        Err(error) => {
            eprintln!("{error}");
            return 2;
        }
    };
    let mode = match args.get(2).map(String::as_str) {
        Some("split") => uniterm_core::layout::PaneLayout::Split,
        Some("dwindle") => uniterm_core::layout::PaneLayout::Dwindle,
        Some("scrolling") => uniterm_core::layout::PaneLayout::Scrolling,
        _ => {
            eprintln!("usage: ut pane layout PANE split|dwindle|scrolling");
            return 2;
        }
    };
    control_mutation(
        socket,
        uniterm_proto::ControlCommand::PaneLayout { pane, mode },
        false,
    )
}

fn move_to_tab(socket: &Path, args: &[String]) -> i32 {
    if !(args.len() == 4 || (args.len() == 3 && args[2] == "--new-tab")) {
        eprintln!("usage: ut pane move PANE PROJECT TAB | ut pane move PANE --new-tab");
        return 2;
    }
    let pane = match resolve_pane_target(args.get(1).map(String::as_str)) {
        Ok(pane) => pane,
        Err(error) => {
            eprintln!("uniterm pane move: {error}");
            return 2;
        }
    };
    let (project, tab) = if args.len() == 4 {
        match resolve_hierarchy_location(socket, &args[2], &args[3]) {
            Ok((project, _, tab)) => (project, Some(tab)),
            Err(error) => {
                eprintln!("uniterm pane move: {error}");
                return 1;
            }
        }
    } else {
        match uniterm_client::pane_list(socket) {
            Ok((_, panes)) => match panes.iter().find(|item| item.id == pane) {
                Some(item) => (item.project, None),
                None => {
                    eprintln!("uniterm pane move: Pane not found");
                    return 1;
                }
            },
            Err(error) => {
                eprintln!("uniterm pane move: {error}");
                return 1;
            }
        }
    };
    control_mutation(
        socket,
        uniterm_proto::ControlCommand::PaneMove { pane, project, tab },
        false,
    )
}

fn split_or_close(socket: &Path, action: &str, args: &[String]) -> i32 {
    let pane = match resolve_pane_target(args.get(1).map(String::as_str)) {
        Ok(pane) => pane,
        Err(error) => {
            eprintln!("uniterm pane {action}: {error}");
            return 2;
        }
    };
    if args
        .iter()
        .skip(2)
        .any(|value| action == "close" || !matches!(value.as_str(), "--vertical" | "--background"))
    {
        eprintln!("usage: ut pane split PANE [--vertical] [--background] | ut pane close PANE");
        return 2;
    }
    let command = if action == "close" {
        uniterm_proto::ControlCommand::PaneClose { pane }
    } else {
        uniterm_proto::ControlCommand::PaneSplit {
            pane,
            axis: if args.iter().any(|value| value == "--vertical") {
                uniterm_proto::SplitAxis::TopBottom
            } else {
                uniterm_proto::SplitAxis::LeftRight
            },
            background: args.iter().any(|value| value == "--background"),
        }
    };
    control_mutation(socket, command, action == "split")
}

fn focus(socket: &Path, args: &[String]) -> i32 {
    match args.len() {
        2 => {
            let Ok(pane) = args[1].parse::<u64>() else {
                eprintln!("uniterm pane focus: pane id must be numeric");
                return 2;
            };
            match uniterm_client::pane_focus(socket, uniterm_core::PaneId(pane)) {
                Ok(true) => 0,
                Ok(false) => {
                    eprintln!("uniterm pane focus: no Pane {pane} in this Workspace");
                    1
                }
                Err(error) => {
                    eprintln!("uniterm pane focus: {error}");
                    1
                }
            }
        }
        4 => {
            let Ok(pane) = args[3].parse::<u32>() else {
                eprintln!("uniterm pane focus: Pane ordinal must be numeric");
                return 2;
            };
            if pane == 0 {
                eprintln!("uniterm pane focus: Pane ordinal is 1-based");
                return 2;
            }
            let (project, project_name, tab) =
                match resolve_hierarchy_location(socket, &args[1], &args[2]) {
                    Ok(location) => location,
                    Err(error) => {
                        eprintln!("uniterm pane focus: {error}");
                        return 1;
                    }
                };
            match uniterm_client::hierarchy_focus(socket, project, tab, Some(pane)) {
                Ok(Some(_)) => 0,
                Ok(None) => {
                    eprintln!(
                        "uniterm pane focus: no Pane {pane} in Project '{project_name}' Tab {tab}"
                    );
                    1
                }
                Err(error) => {
                    eprintln!("uniterm pane focus: {error}");
                    1
                }
            }
        }
        _ => {
            eprintln!(
                "uniterm pane focus: usage: ut pane focus <pane-id> | <project> <tab> <pane> [-w Workspace]"
            );
            2
        }
    }
}

fn read(socket: &Path, args: &[String]) -> i32 {
    let pane_value = args.get(1).filter(|value| !value.starts_with('-'));
    let pane = match resolve_pane_target(pane_value.map(String::as_str)) {
        Ok(pane) => pane,
        Err(error) => {
            eprintln!("uniterm pane read: {error}");
            return 2;
        }
    };
    let lines = args
        .iter()
        .position(|value| value == "--lines")
        .and_then(|index| args.get(index + 1))
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(200);
    let json = args.iter().any(|value| value == "--json");
    match uniterm_client::pane_read(socket, pane, lines) {
        Ok(Some((text, truncated))) if json => {
            println!(
                "{}",
                serde_json::json!({
                    "pane": pane.0,
                    "text": text,
                    "truncated": truncated,
                })
            );
            0
        }
        Ok(Some((text, truncated))) => {
            print!("{text}");
            if !text.ends_with('\n') {
                println!();
            }
            if truncated {
                eprintln!("uniterm pane read: output exceeds 256 KiB; oldest bytes were dropped");
            }
            0
        }
        Ok(None) => {
            eprintln!("uniterm pane read: no Pane {}", pane.0);
            1
        }
        Err(error) => {
            eprintln!("uniterm pane read: {error}");
            1
        }
    }
}

fn submit(socket: &Path, args: &[String]) -> i32 {
    let pane = match resolve_pane_target(args.get(1).map(String::as_str)) {
        Ok(pane) => pane,
        Err(error) => {
            eprintln!("uniterm pane submit: {error}");
            return 2;
        }
    };
    paste_to_pane(socket, pane, "", true)
}

fn send(socket: &Path, args: &[String]) -> i32 {
    let Some(value) = args.get(1) else {
        eprintln!("uniterm pane send-keys: usage: ut pane send-keys PANE TEXT [--enter]");
        return 2;
    };
    let pane = match resolve_pane_target(Some(value)) {
        Ok(pane) => pane,
        Err(error) => {
            eprintln!("uniterm pane send-keys: {error}");
            return 2;
        }
    };
    let Some(text) = args.get(2) else {
        eprintln!("uniterm pane send-keys: TEXT is required");
        return 2;
    };
    let submit = args[0] == "prompt" || args.iter().skip(3).any(|value| value == "--enter");
    if submit || args[0] == "paste" {
        return paste_to_pane(socket, pane, text, submit);
    }
    send_keys(socket, pane, text, "pane send-keys")
}

fn wait_output(socket: &Path, args: &[String]) -> i32 {
    let (Some(pane_value), Some(needle)) = (args.get(1), args.get(2)) else {
        eprintln!("uniterm pane wait-output: usage: ut pane wait-output PANE TEXT [--timeout SECONDS] [--json]");
        return 2;
    };
    let pane = match resolve_pane_target(Some(pane_value)) {
        Ok(pane) => pane,
        Err(error) => {
            eprintln!("uniterm pane wait-output: {error}");
            return 2;
        }
    };
    match uniterm_client::pane_wait_output(socket, pane, needle.clone(), wait_timeout(args)) {
        Ok(result) if args.iter().any(|value| value == "--json") => {
            println!(
                "{}",
                serde_json::json!({
                    "pane": pane.0,
                    "found": result.found,
                    "matched": result.matched,
                    "timed_out": result.timed_out,
                    "text": result.text,
                    "truncated": result.truncated,
                })
            );
            i32::from(!result.matched)
        }
        Ok(result) if result.matched => 0,
        Ok(result) if !result.found => {
            eprintln!("uniterm pane wait-output: no Pane {}", pane.0);
            1
        }
        Ok(_) => {
            eprintln!("uniterm pane wait-output: timed out");
            1
        }
        Err(error) => {
            eprintln!("uniterm pane wait-output: {error}");
            1
        }
    }
}

fn metadata(socket: &Path, args: &[String]) -> i32 {
    let Some(pane) = args.get(1).and_then(|value| value.parse::<u64>().ok()) else {
        eprintln!("uniterm pane metadata: pane id must be numeric");
        return 2;
    };
    let (Some(key), Some(value)) = (args.get(2), args.get(3)) else {
        eprintln!("uniterm pane metadata: key and value are required (empty value removes)");
        return 2;
    };
    let ttl_seconds = args
        .iter()
        .position(|value| value == "--ttl")
        .and_then(|index| args.get(index + 1))
        .and_then(|value| value.parse().ok());
    match uniterm_client::control(
        socket,
        uniterm_proto::ClientMessage::PaneMetadata {
            pane: uniterm_core::PaneId(pane),
            key: key.clone(),
            value: value.clone(),
            ttl_seconds,
        },
    ) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("uniterm pane metadata: {error}");
            1
        }
    }
}
