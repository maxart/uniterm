//! Instruction dispatch, waiting queue and delegation.

use crate::{project_socket, resolve_pane_target};

pub(super) fn instruction(args: &[String]) -> i32 {
    let (socket, args) = match project_socket(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("uniterm instruction: {error}");
            return 2;
        }
    };
    let json = args.iter().any(|arg| arg == "--json");
    let args: Vec<_> = args.into_iter().filter(|arg| arg != "--json").collect();
    match args.first().map(String::as_str) {
        None | Some("list" | "ls") => {
            if args.len() > 1 {
                eprintln!(
                    "uniterm instruction list: usage: ut instruction list [-w Workspace] [--json]"
                );
                return 2;
            }
            match uniterm_client::instruction_list(&socket) {
                Ok(items) if json => match serde_json::to_string_pretty(&items) {
                    Ok(output) => {
                        println!("{output}");
                        0
                    }
                    Err(error) => {
                        eprintln!("uniterm instruction list: could not encode JSON: {error}");
                        1
                    }
                },
                Ok(items) if items.is_empty() => {
                    println!("no queued instructions");
                    0
                }
                Ok(items) => {
                    for item in items {
                        let agent = item.agent.as_deref().unwrap_or("agent");
                        let location = if item.project.is_some() {
                            format!(
                                "{} / Tab {} / Pane {}",
                                item.project_name, item.tab, item.pane.0
                            )
                        } else {
                            format!("Overwatch / Pane {}", item.pane.0)
                        };
                        println!(
                            "{}\t{}\t{}\t{}\t{}",
                            item.id,
                            location,
                            agent,
                            item.author.label(),
                            item.text
                        );
                    }
                    0
                }
                Err(error) => {
                    eprintln!("uniterm instruction list: {error}");
                    1
                }
            }
        }
        Some("add" | "queue") => {
            let pane = match resolve_pane_target(args.get(1).map(String::as_str)) {
                Ok(pane) => pane,
                Err(error) => {
                    eprintln!("uniterm instruction add: {error}");
                    return 2;
                }
            };
            let text = args.get(2..).unwrap_or_default().join(" ");
            if text.trim().is_empty() {
                eprintln!("uniterm instruction add: instruction text is required");
                return 2;
            }
            match uniterm_client::instruction_add(
                &socket,
                pane,
                uniterm_core::InstructionAuthor::Cli,
                text,
            ) {
                Ok((id, true, true, items)) => {
                    print_instruction_change(json, id, true, true, &items);
                    0
                }
                Ok((_, false, _, _)) => {
                    eprintln!("uniterm instruction add: no Pane {}", pane.0);
                    1
                }
                Ok(_) => {
                    eprintln!(
                        "uniterm instruction add: Pane {} has no active agent invocation",
                        pane.0
                    );
                    1
                }
                Err(error) => {
                    eprintln!("uniterm instruction add: {error}");
                    1
                }
            }
        }
        Some("replace") => {
            let Some(id) = args.get(1).and_then(|value| value.parse::<u64>().ok()) else {
                eprintln!("uniterm instruction replace: a numeric instruction id is required");
                return 2;
            };
            let text = args.get(2..).unwrap_or_default().join(" ");
            if text.trim().is_empty() {
                eprintln!("uniterm instruction replace: instruction text is required");
                return 2;
            }
            match uniterm_client::instruction_replace(
                &socket,
                id,
                uniterm_core::InstructionAuthor::Cli,
                text,
            ) {
                Ok((new_id, found, accepted, items)) => {
                    print_instruction_change(json, new_id, found, accepted, &items);
                    if found && accepted {
                        0
                    } else {
                        1
                    }
                }
                Err(error) => {
                    eprintln!("uniterm instruction replace: {error}");
                    1
                }
            }
        }
        Some(command @ ("cancel" | "send-now" | "now")) => {
            let Some(id) = args.get(1).and_then(|value| value.parse::<u64>().ok()) else {
                eprintln!("uniterm instruction {command}: a numeric instruction id is required");
                return 2;
            };
            if args.len() != 2 {
                eprintln!("uniterm instruction {command}: unexpected arguments");
                return 2;
            }
            let result = if command == "cancel" {
                uniterm_client::instruction_cancel(&socket, id)
            } else {
                uniterm_client::instruction_send_now(&socket, id)
            };
            match result {
                Ok((result_id, found, accepted, items)) => {
                    print_instruction_change(json, result_id, found, accepted, &items);
                    if found && accepted {
                        0
                    } else {
                        1
                    }
                }
                Err(error) => {
                    eprintln!("uniterm instruction {command}: {error}");
                    1
                }
            }
        }
        Some(other) => {
            eprintln!("uniterm instruction: unknown command '{other}'");
            eprintln!(
                "usage: ut instruction <list|add|replace|cancel|send-now> ... [-w Workspace] [--json]"
            );
            2
        }
    }
}

fn print_instruction_change(
    json: bool,
    id: u64,
    found: bool,
    accepted: bool,
    items: &[uniterm_proto::InstructionEntry],
) {
    if json {
        println!(
            "{}",
            serde_json::json!({
                "id": id,
                "found": found,
                "accepted": accepted,
                "items": items,
            })
        );
    } else if found && accepted {
        println!("instruction {id} accepted");
    } else if !found {
        eprintln!("no queued instruction {id}");
    } else {
        eprintln!("instruction {id} could not be accepted");
    }
}

pub(super) fn waiting(args: &[String]) -> i32 {
    let (socket, args) = match project_socket(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("uniterm waiting: {error}");
            return 2;
        }
    };
    match args.first().map(String::as_str) {
        None | Some("list" | "ls") => {
            let options: &[String] = if args.is_empty() { &args } else { &args[1..] };
            if options.iter().any(|arg| arg != "--json") {
                eprintln!("uniterm waiting list: usage: ut waiting list [-w Workspace] [--json]");
                return 2;
            }
            match uniterm_client::waiting_list(&socket) {
                Ok(items) if args.iter().any(|arg| arg == "--json") => {
                    match serde_json::to_string_pretty(&items) {
                        Ok(output) => {
                            println!("{output}");
                            0
                        }
                        Err(error) => {
                            eprintln!("uniterm waiting list: could not encode JSON: {error}");
                            1
                        }
                    }
                }
                Ok(items) if items.is_empty() => {
                    println!("no waiting items");
                    0
                }
                Ok(items) => {
                    for item in items {
                        let agent = item.agent.as_deref().unwrap_or("agent");
                        let location = if item.project.is_some() {
                            format!(
                                "{} / Tab {} / Pane {}",
                                item.project_name, item.tab, item.pane.0
                            )
                        } else {
                            format!("{} / Pane {}", item.project_name, item.pane.0)
                        };
                        println!(
                            "{}\t{}\t{}\t{}\t{}",
                            item.id,
                            item.kind.label(),
                            location,
                            agent,
                            item.summary
                        );
                    }
                    0
                }
                Err(error) => {
                    eprintln!("uniterm waiting list: {error}");
                    1
                }
            }
        }
        Some(
            command @ ("focus" | "answer" | "approve" | "dismiss" | "stop" | "resume" | "rollback"),
        ) => {
            let Some(id) = args.get(1).and_then(|value| value.parse::<u64>().ok()) else {
                eprintln!("uniterm waiting {command}: a numeric waiting id is required");
                return 2;
            };
            let (action, text) = match command {
                "approve" => (uniterm_proto::WaitingAction::Approve, String::new()),
                "focus" => (uniterm_proto::WaitingAction::Focus, String::new()),
                "dismiss" => (uniterm_proto::WaitingAction::Dismiss, String::new()),
                "stop" => (uniterm_proto::WaitingAction::Stop, String::new()),
                "resume" => (uniterm_proto::WaitingAction::Resume, String::new()),
                "rollback" => (uniterm_proto::WaitingAction::Rollback, String::new()),
                "answer" => {
                    let text = args[2..].join(" ");
                    if text.trim().is_empty() {
                        eprintln!("uniterm waiting answer: answer text is required");
                        return 2;
                    }
                    (uniterm_proto::WaitingAction::Answer, text)
                }
                _ => unreachable!(),
            };
            match uniterm_client::waiting_act(&socket, id, action, text) {
                Ok((false, _, _)) => {
                    eprintln!("uniterm waiting {command}: no active waiting item {id}");
                    1
                }
                Ok((true, false, _)) => {
                    eprintln!("uniterm waiting {command}: item {id} could not accept the action");
                    1
                }
                Ok((true, true, _)) => 0,
                Err(error) => {
                    eprintln!("uniterm waiting {command}: {error}");
                    1
                }
            }
        }
        Some(other) => {
            eprintln!("uniterm waiting: unknown command '{other}'");
            eprintln!("usage: ut waiting <list|focus|answer|approve|dismiss|stop|resume|rollback> ... [-w Workspace]");
            2
        }
    }
}

pub(super) fn delegate(args: &[String]) -> i32 {
    let (socket, args) = match project_socket(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("uniterm delegate: {error}");
            return 2;
        }
    };
    let pane_arg = |index: usize, command: &str| -> Option<uniterm_core::PaneId> {
        let Some(id) = args.get(index).and_then(|value| value.parse::<u64>().ok()) else {
            eprintln!("uniterm delegate {command}: a numeric Pane id is required");
            return None;
        };
        Some(uniterm_core::PaneId(id))
    };
    let verb = args.first().map(String::as_str);
    if matches!(verb, Some("arm" | "disarm")) && args.len() != 2
        || verb == Some("explain") && !(args.len() == 2 || args.len() == 3 && args[2] == "--json")
    {
        eprintln!("usage: ut delegate arm|disarm PANE; ut delegate explain PANE [--json]");
        return 2;
    }
    match verb {
        Some("arm") => {
            let Some(pane) = pane_arg(1, "arm") else {
                return 2;
            };
            // The verb itself is the human's explicit consent: typing
            // `ut delegate arm` is the confirm step, so the client protocol
            // carries no further confirmation flag (docs/19).
            match uniterm_client::delegation_arm(&socket, pane) {
                Ok(None) => {
                    println!("Pane {} delegation request applied; use delegate status to inspect remaining consent", pane.0);
                    0
                }
                Ok(Some(reason)) => {
                    eprintln!("uniterm delegate arm: {reason}");
                    1
                }
                Err(error) => {
                    eprintln!("uniterm delegate arm: {error}");
                    1
                }
            }
        }
        Some("disarm") => {
            let Some(pane) = pane_arg(1, "disarm") else {
                return 2;
            };
            match uniterm_client::delegation_disarm(&socket, pane) {
                Ok(_) => {
                    println!("Pane {} delegation disarmed", pane.0);
                    0
                }
                Err(error) => {
                    eprintln!("uniterm delegate disarm: {error}");
                    1
                }
            }
        }
        None | Some("status" | "ls" | "list") => {
            let options: &[String] = if args.is_empty() { &args } else { &args[1..] };
            let pane = options.iter().find_map(|value| value.parse::<u64>().ok());
            let json = options.iter().any(|arg| arg == "--json");
            if options
                .iter()
                .filter(|arg| arg.parse::<u64>().is_ok())
                .count()
                > 1
                || options
                    .iter()
                    .any(|arg| arg != "--json" && arg.parse::<u64>().is_err())
            {
                eprintln!("uniterm delegate status: usage: ut delegate status [PANE] [-w Workspace] [--json]");
                return 2;
            }
            match uniterm_client::delegation_status(&socket, pane.map(uniterm_core::PaneId)) {
                Ok(entries) if json => match serde_json::to_string_pretty(&entries) {
                    Ok(output) => {
                        println!("{output}");
                        0
                    }
                    Err(error) => {
                        eprintln!("uniterm delegate status: could not encode JSON: {error}");
                        1
                    }
                },
                Ok(entries) if entries.is_empty() => {
                    println!("no armed panes");
                    0
                }
                Ok(entries) => {
                    for entry in entries {
                        if entry.unlimited {
                            println!(
                                "Pane {}\t{}\t{} answers used (unlimited)",
                                entry.pane.0, entry.agent, entry.answers_used
                            );
                        } else {
                            println!(
                                "Pane {}\t{}\t{}/{} answers used",
                                entry.pane.0,
                                entry.agent,
                                entry.answers_used,
                                entry.answers_used + entry.answers_remaining
                            );
                        }
                    }
                    0
                }
                Err(error) => {
                    eprintln!("uniterm delegate status: {error}");
                    1
                }
            }
        }
        Some("explain") => {
            let Some(pane) = pane_arg(1, "explain") else {
                return 2;
            };
            let json = args.iter().any(|arg| arg == "--json");
            match uniterm_client::delegation_explain(&socket, pane) {
                Ok((found, verdict)) if json => {
                    let output = serde_json::json!({ "armed": found, "verdict": verdict });
                    match serde_json::to_string_pretty(&output) {
                        Ok(output) => {
                            println!("{output}");
                            0
                        }
                        Err(error) => {
                            eprintln!("uniterm delegate explain: could not encode JSON: {error}");
                            1
                        }
                    }
                }
                Ok((_, verdict)) => {
                    match verdict {
                        uniterm_core::DelegateVerdict::Allow => {
                            println!("Pane {} would auto-answer the active prompt", pane.0);
                        }
                        uniterm_core::DelegateVerdict::Withhold { reason } => {
                            println!("Pane {} would withhold: {reason}", pane.0);
                        }
                    }
                    0
                }
                Err(error) => {
                    eprintln!("uniterm delegate explain: {error}");
                    1
                }
            }
        }
        Some(other) => {
            eprintln!("uniterm delegate: unknown command '{other}'");
            eprintln!("usage: ut delegate <arm|disarm|status|explain> ... [-w Workspace]");
            2
        }
    }
}
