//! Agent inspection, launch, interaction and attachment.

use crate::{
    agent_hook, agent_watch, control_mutation, paste_to_pane, project_socket, resolve_pane_target,
    send_keys, terminal_safe, wait_timeout,
};
use std::path::{Path, PathBuf};

pub(super) fn command(args: &[String]) -> i32 {
    if args.first().map(String::as_str) == Some("manifests") {
        return validate_manifest(args);
    }
    // Hooks and connector setup are local: no Workspace socket is involved.
    if let Some(verb @ ("hook" | "connector" | "inbox-context")) = args.first().map(String::as_str)
    {
        return agent_hook::command(verb, &args[1..]);
    }
    let (socket, args) = match project_socket(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("uniterm agent: {error}");
            return 2;
        }
    };
    match args.first().map(String::as_str) {
        Some("wait")
            if args
                .iter()
                .any(|arg| matches!(arg.as_str(), "--help" | "-h")) =>
        {
            println!("Usage: ut agent wait PANE STATUS [--timeout SECONDS] [-w WORKSPACE]\nStatuses: starting, working, tool, permission, question, idle, error, exited, unknown.\nIdle includes pauses between loop iterations; it does not mean the task is complete.\nEvents: ut agent wait PANE --event notification|permission|loop-stopped [--after SEQUENCE] [--timeout SECONDS]");
            0
        }
        Some("watch") => agent_watch::command(&socket, &args[1..], false),
        Some("wait") if args.iter().any(|arg| arg == "--event") => {
            agent_watch::command(&socket, &args[1..], true)
        }
        Some("list") => list(&socket, &args),
        Some("explain") => explain(&socket, &args),
        Some("auto-approve") => auto_approve(&socket, &args),
        Some("start") => start(&socket, &args),
        Some("prompt" | "send-keys") => send(&socket, &args),
        Some("read") => read(&socket, &args),
        Some("wait") => wait(&socket, &args),
        Some("attach") => attach(&socket, &args),
        _ => {
            eprintln!("uniterm agent: usage: ut agent <list|start|prompt|send-keys|read|wait|attach|explain> ...");
            2
        }
    }
}

fn validate_manifest(args: &[String]) -> i32 {
    if args.get(1).map(String::as_str) != Some("validate") || args.len() != 3 {
        eprintln!("uniterm agent manifests: usage: ut agent manifests validate PATH");
        return 2;
    }
    let path = PathBuf::from(&args[2]);
    match uniterm_server::providers::validate_file(&path) {
        Ok(summary) => {
            println!(
                "{}: valid manifest {} ({} providers, {} rules)",
                terminal_safe(&path.display().to_string()),
                summary.manifest_version,
                summary.providers,
                summary.rules,
            );
            0
        }
        Err(error) => {
            eprintln!(
                "uniterm agent manifests validate: {}",
                terminal_safe(&error)
            );
            1
        }
    }
}

fn list(socket: &Path, args: &[String]) -> i32 {
    let json = args.iter().any(|value| value == "--json");
    let entries =
        match uniterm_client::control_request(socket, uniterm_proto::ControlCommand::AgentList) {
            Ok(response) => match response.result {
                Some(uniterm_proto::ControlResult::Fleet { entries, .. }) => entries,
                _ => {
                    eprintln!(
                        "uniterm agent list: {}",
                        response
                            .error
                            .map_or("unexpected control result".to_string(), |error| {
                                error.message
                            })
                    );
                    return 1;
                }
            },
            Err(error) => {
                eprintln!("uniterm agent list: {error}");
                return 1;
            }
        };
    if json {
        let workspace = socket
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        match serde_json::to_string(&serde_json::json!({
            "workspace": workspace,
            "agents": entries,
        })) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("uniterm agent list: could not encode JSON: {error}");
                return 1;
            }
        }
        return 0;
    }
    if entries.is_empty() {
        println!("no agents are running in this Workspace");
        return 0;
    }
    println!(
        "{:<6} {:<10} {:<11} {:<18} {:<14} evidence",
        "pane", "agent", "status", "project", "tab"
    );
    for entry in entries {
        let tab = if entry.tab_name.is_empty() {
            entry.tab.to_string()
        } else {
            format!("{}:{}", entry.tab, entry.tab_name)
        };
        println!(
            "{:<6} {:<10} {:<11} {:<18} {:<14} {}",
            entry.pane_id.0,
            terminal_safe(&entry.agent),
            entry.status.label(),
            terminal_safe(&entry.project_name),
            terminal_safe(&tab),
            terminal_safe(&entry.evidence)
        );
    }
    0
}

fn explain(socket: &Path, args: &[String]) -> i32 {
    let json = args.iter().any(|arg| arg == "--json");
    let values: Vec<_> = args[1..]
        .iter()
        .filter(|arg| arg.as_str() != "--json")
        .collect();
    if values.len() > 1 {
        eprintln!("usage: ut agent explain [PANE] [--json]");
        return 2;
    }
    let pane = match values.first() {
        Some(value) => match resolve_pane_target(Some(value)) {
            Ok(id) => Some(id),
            Err(error) => {
                eprintln!("uniterm agent explain: {error}");
                return 2;
            }
        },
        None => None,
    };
    match uniterm_client::agent_explain(socket, pane) {
        Ok(entries) if json => {
            println!("{}", serde_json::json!({"agents":entries}));
            0
        }
        Ok(entries) if entries.is_empty() => {
            println!("no matching Panes");
            0
        }
        Ok(entries) => {
            for entry in entries {
                print_detection(&entry);
            }
            0
        }
        Err(error) => {
            eprintln!("uniterm agent explain: {error}");
            1
        }
    }
}

fn print_detection(entry: &uniterm_proto::AgentDetectionInfo) {
    println!(
        "pane {}  Project {} / Tab {}  {}  {}  {:?}",
        entry.pane.0,
        entry.project.0,
        entry.tab,
        terminal_safe(entry.agent.as_deref().unwrap_or("no agent")),
        entry.status.label(),
        entry.authority,
    );
    println!("  evidence: {}", terminal_safe(&entry.evidence));
    if let Some(session) = &entry.details.session_id {
        println!("  session: {}", terminal_safe(session));
    }
    if let Some(path) = &entry.details.transcript_path {
        println!("  transcript: {}", terminal_safe(path));
    }
    if let Some(notification) = &entry.details.last_notification {
        println!(
            "  notification ({}): {}",
            terminal_safe(&notification.kind),
            terminal_safe(&notification.message)
        );
    }
    if let Some(permission) = &entry.details.pending_permission {
        println!(
            "  permission: {} {}",
            terminal_safe(&permission.tool),
            terminal_safe(&permission.preview)
        );
    }
    if let Some(waiting) = entry.waiting {
        println!("  waiting id: {waiting}");
    }
    if let Some(loop_state) = &entry.details.loop_state {
        println!("  loop: {}", loop_state.state.label());
    }

    if let Some(pid) = entry.foreground_pid {
        println!("  process group: {pid}");
    }
    println!(
        "  source: {:?}  precedence: {}",
        entry.provenance.source, entry.provenance.precedence
    );
    if let Some(version) = &entry.provenance.manifest_version {
        println!("  manifest version: {}", terminal_safe(version));
    }
    if let Some(rule) = &entry.provenance.matched_rule {
        println!("  matched rule: {}", terminal_safe(rule));
    }
    if let Some(confidence) = entry.provenance.confidence {
        println!("  confidence: {confidence}");
    }
    if let Some(dwell_ms) = entry.provenance.dwell_ms {
        println!("  dwell hint: {dwell_ms} ms");
    }
    if !entry.provenance.capabilities.is_empty() {
        let capabilities = entry
            .provenance
            .capabilities
            .iter()
            .map(|capability| format!("{capability:?}").to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join(", ");
        println!("  capabilities: {capabilities}");
    }
    println!(
        "  evidence timestamp: {} ms since epoch",
        entry.provenance.evidence_timestamp_ms
    );
    if let Some(pid) = entry.provenance.invocation_pid {
        println!("  invocation pid: {pid}");
    }
}

fn auto_approve(socket: &Path, args: &[String]) -> i32 {
    let enabled = match args.get(1).map(String::as_str) {
        None | Some("status") => None,
        Some("on") => Some(true),
        Some("off") => Some(false),
        _ => {
            eprintln!("usage: ut agent auto-approve on|off|status [-w Workspace]");
            return 2;
        }
    };
    if args.len() > 2 {
        eprintln!("usage: ut agent auto-approve on|off|status [-w Workspace]");
        return 2;
    }
    match uniterm_client::control_request(
        socket,
        uniterm_proto::ControlCommand::AutoApprove {
            enabled,
            confirmed: false,
        },
    ) {
        Ok(response) => match response.result {
            Some(uniterm_proto::ControlResult::AutoApproval {
                enabled, persist, ..
            }) => {
                println!(
                    "auto-approve: {} (this Workspace; {})",
                    if enabled { "on" } else { "off" },
                    if persist {
                        "saved across restarts until turned off"
                    } else {
                        "resets on server restart"
                    }
                );
                0
            }
            _ => {
                eprintln!(
                    "uniterm auto-approve: {}",
                    response
                        .error
                        .map_or_else(|| "unexpected response".into(), |error| error.message)
                );
                1
            }
        },
        Err(error) => {
            eprintln!("uniterm auto-approve: {error}");
            1
        }
    }
}

fn start(socket: &Path, args: &[String]) -> i32 {
    let Some(agent) = args.get(1) else {
        eprintln!("uniterm agent start: usage: ut agent start NAME [--current|--tab|--stack] [--pane PANE] [--background]");
        return 2;
    };
    if args
        .iter()
        .skip(2)
        .filter(|value| matches!(value.as_str(), "--current" | "--tab" | "--stack"))
        .count()
        > 1
    {
        eprintln!("uniterm agent start: choose one of --current, --tab, or --stack");
        return 2;
    }
    let target = if args.iter().skip(2).any(|value| value == "--current") {
        uniterm_proto::LaunchTarget::CurrentPane
    } else if args.iter().any(|value| value == "--stack") {
        uniterm_proto::LaunchTarget::NewStack
    } else if args.iter().any(|value| value == "--tab") {
        uniterm_proto::LaunchTarget::NewWindow
    } else {
        uniterm_proto::LaunchTarget::NewPane
    };
    let mut pane = None;
    let mut background = false;
    let mut options = args.iter().skip(2);
    while let Some(option) = options.next() {
        match option.as_str() {
            "--background" => background = true,
            "--current" | "--tab" | "--stack" => {}
            "--pane" => {
                pane = match options.next().and_then(|value| value.parse::<u64>().ok()) {
                    Some(id) => Some(uniterm_core::PaneId(id)),
                    None => {
                        eprintln!("uniterm agent start: --pane requires a Pane id");
                        return 2;
                    }
                };
            }
            _ => {
                eprintln!("uniterm agent start: unknown option '{option}'");
                return 2;
            }
        }
    }
    control_mutation(
        socket,
        uniterm_proto::ControlCommand::AgentLaunch {
            agent: agent.clone(),
            target,
            pane,
            background,
        },
        true,
    )
}

fn send(socket: &Path, args: &[String]) -> i32 {
    let (Some(pane_value), Some(text)) = (args.get(1), args.get(2)) else {
        eprintln!("uniterm agent prompt: usage: ut agent prompt PANE TEXT");
        return 2;
    };
    let pane = match resolve_pane_target(Some(pane_value)) {
        Ok(pane) => pane,
        Err(error) => {
            eprintln!("uniterm agent prompt: {error}");
            return 2;
        }
    };
    if args[0] == "prompt" || args.iter().skip(3).any(|value| value == "--enter") {
        return paste_to_pane(socket, pane, text, true);
    }
    send_keys(socket, pane, text, "agent prompt")
}

fn read(socket: &Path, args: &[String]) -> i32 {
    let pane = match resolve_pane_target(args.get(1).map(String::as_str)) {
        Ok(pane) => pane,
        Err(error) => {
            eprintln!("uniterm agent read: {error}");
            return 2;
        }
    };
    match uniterm_client::pane_read(socket, pane, 200) {
        Ok(Some((text, _))) => {
            println!("{text}");
            0
        }
        Ok(None) => {
            eprintln!("uniterm agent read: no Pane {}", pane.0);
            1
        }
        Err(error) => {
            eprintln!("uniterm agent read: {error}");
            1
        }
    }
}

fn wait(socket: &Path, args: &[String]) -> i32 {
    let (Some(pane_value), Some(status_value)) = (args.get(1), args.get(2)) else {
        eprintln!("uniterm agent wait: usage: ut agent wait PANE STATUS [--timeout SECONDS]");
        return 2;
    };
    let pane = match resolve_pane_target(Some(pane_value)) {
        Ok(pane) => pane,
        Err(error) => {
            eprintln!("uniterm agent wait: {error}");
            return 2;
        }
    };
    let Some(status) = parse_agent_status(status_value) else {
        eprintln!("uniterm agent wait: unknown status '{status_value}'");
        return 2;
    };
    match uniterm_client::agent_wait(socket, pane, status, wait_timeout(args)) {
        Ok(result) if result.matched => 0,
        Ok(result) if !result.found => {
            eprintln!("uniterm agent wait: no Pane {}", pane.0);
            1
        }
        Ok(result) => {
            eprintln!(
                "uniterm agent wait: timed out (current: {})",
                result
                    .status
                    .map_or("none", uniterm_core::AgentStatus::label)
            );
            1
        }
        Err(error) => {
            eprintln!("uniterm agent wait: {error}");
            1
        }
    }
}

fn attach(socket: &Path, args: &[String]) -> i32 {
    let role = if args.iter().skip(2).any(|value| value == "--observe") {
        uniterm_proto::PaneAttachRole::Observer
    } else if args.iter().skip(2).any(|value| value == "--takeover") {
        uniterm_proto::PaneAttachRole::Takeover
    } else {
        uniterm_proto::PaneAttachRole::Controller
    };
    if let Some(flag) = args
        .iter()
        .skip(2)
        .find(|value| !matches!(value.as_str(), "--observe" | "--takeover"))
    {
        eprintln!("uniterm agent attach: unknown option '{flag}'");
        return 2;
    }
    if args.iter().any(|value| value == "--observe")
        && args.iter().any(|value| value == "--takeover")
    {
        eprintln!("uniterm agent attach: choose either --observe or --takeover");
        return 2;
    }
    let pane = match resolve_pane_target(args.get(1).map(String::as_str)) {
        Ok(pane) => pane,
        Err(error) => {
            eprintln!("uniterm agent attach: {error}");
            return 2;
        }
    };
    if std::env::var_os("UNITERM_SOCKET").is_some() {
        return match uniterm_client::pane_focus(socket, pane) {
            Ok(true) => 0,
            Ok(false) => {
                eprintln!("uniterm agent attach: no Pane {}", pane.0);
                1
            }
            Err(error) => {
                eprintln!("uniterm agent attach: {error}");
                1
            }
        };
    }
    match uniterm_client::pane_attach(socket, pane, role) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("uniterm agent attach: {error}");
            1
        }
    }
}

fn parse_agent_status(value: &str) -> Option<uniterm_core::AgentStatus> {
    use uniterm_core::AgentStatus;
    Some(match value.to_ascii_lowercase().as_str() {
        "unknown" => AgentStatus::Unknown,
        "starting" => AgentStatus::Starting,
        "working" => AgentStatus::Working,
        "tool" => AgentStatus::Tool,
        "permission" => AgentStatus::Permission,
        "question" => AgentStatus::Question,
        "idle" => AgentStatus::Idle,
        "error" => AgentStatus::Error,
        "exited" => AgentStatus::Exited,
        _ => return None,
    })
}
