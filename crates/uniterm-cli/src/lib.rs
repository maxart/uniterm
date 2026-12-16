//! The `uniterm` CLI front-end, shared by the `uniterm` and `ut` binaries.
//!
//! Dispatch and common targeting live here. Each command family owns its
//! argument handling, client requests and output.

#![cfg(unix)]

use crate::session::{attach_loop, create_workspace, ensure_workspace_available};
use crate::workspace::{
    checked_socket_path, default_workspace, probe_socket, remembered_workspace_names,
    running_workspace_sockets, workspace_sockets, SocketHealth,
};
use std::path::{Path, PathBuf};
use uniterm_server::server::{default_socket_path, socket_dir};

#[macro_use]
mod output;
mod agent;
mod agent_hook;
mod agent_watch;
mod completion;
mod desktop_migration;
mod doctor;
mod doctor_inventory;
mod help;
mod inbox;
mod machines;
mod migration;
mod orchestration;
mod overwatch;
mod pane;
mod project;
mod remote;
mod session;
mod settings;
mod startup;
mod supervision;
mod tab;
mod today;
mod update;
mod workspace;

/// Parse argv and dispatch; returns the process exit code.
pub fn run() -> i32 {
    output::reset();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rc = match args.first().map(String::as_str) {
        Some("--completions")
            if args.get(1).map(String::as_str) == Some("bash") && args.len() == 2 =>
        {
            print!("{}", completion::BASH);
            0
        }
        Some("--completions") => {
            eprintln!("usage: ut --completions bash");
            2
        }
        Some("--completion-candidates") => completion::candidates(&args[1..]),
        Some("doctor") => doctor::command(&args[1..]),
        Some("update") => update::command(&args[1..]),
        Some("--internal-update-workspaces") => update::update_workspaces(),
        Some("--internal-live-server") => update::candidate(&args[1..]),
        Some("serve") => session::serve(&args[1..]),
        Some("attach" | "att" | "a") => session::attach(&args[1..]),
        Some("machine" | "machines") => machines::cmd(&args[1..]),
        Some("inbox-peer") if args.len() == 1 => inbox::peer_helper(false),
        Some("inbox-peer") if args.len() == 2 && args[1] == "--manage" => inbox::peer_helper(true),
        Some("machine-catalog") => machines::catalog(),
        Some("servers") => match project_socket(&args[1..]) {
            Ok((socket, rest)) if rest.is_empty() => {
                control_mutation(&socket, uniterm_proto::ControlCommand::ServersOpen, false)
            }
            _ => 2,
        },
        Some("remote" | "--remote") => remote::cmd_remote(&args[1..]),
        Some("remote-bridge") => remote::cmd_remote_bridge(&args[1..]),
        Some("--resume-remote-client") => remote::resume_client(&args[1..]),
        Some("remote-check") => remote::cmd_remote_check(&args[1..]),
        Some("workspace" | "ws") => workspace::command(&args[1..]),
        Some("project" | "p") => project::command(&args[1..]),
        Some("tab") => tab::command(&args[1..]),
        Some("files") => cmd_files(&args[1..]),
        Some("inbox" | "board") => inbox::command(&args[1..]),
        Some("overwatch" | "watcher") => overwatch::command(&args[1..]),
        Some("today" | "timeline") => today::command(&args[1..]),
        Some("switcher") => cmd_switcher(&args[1..]),
        Some("privacy") => settings::privacy(&args[1..]),
        Some("agent") => agent::command(&args[1..]),
        Some("instruction" | "instructions" | "steer") => supervision::instruction(&args[1..]),
        Some("run" | "runs") => orchestration::run(&args[1..]),
        Some("artifact" | "artifacts") => orchestration::artifact(&args[1..]),
        Some("waiting" | "wait") => supervision::waiting(&args[1..]),
        Some("delegate" | "delegation") => supervision::delegate(&args[1..]),
        Some("pane") => pane::command(&args[1..]),
        Some("config") => settings::config(&args[1..]),
        Some("migrate") => migration::migrate(&args[1..]),
        Some("new-workspace" | "new-session" | "new") => session::new_session(&args[1..]),
        Some("ls" | "list") => workspace::ls(),
        Some("kill") => workspace::kill(&args[1..]),
        Some("relay") => orchestration::submit("relay", &args[1..]),
        Some("workflow") => orchestration::submit("workflow", &args[1..]),
        Some("--skill") => {
            match args.get(1).map(String::as_str) {
                Some("monitoring" | "manage-uniterm") => print!(
                    "{}",
                    include_str!("../../../skills/manage-uniterm/SKILL.md")
                ),
                None => print!("{}", include_str!("../../../docs/uniterm-skill.md")),
                _ => {
                    eprintln!("usage: ut --skill [monitoring|manage-uniterm]");
                    return 2;
                }
            }
            0
        }
        Some("help") if args.len() > 1 => help::print_help_search(&args[1..].join(" ")),
        Some("--version" | "-V") => {
            // A release build prints the bare version; any other build
            // carries a -dev+g<commit> suffix (see build.rs).
            println!("uniterm {}", uniterm_proto::BUILD_VERSION);
            0
        }
        Some("--help" | "-h") => {
            help::print_help();
            0
        }
        // No args: attach to (or create) the configured default Workspace.
        None => session::up(&[]),
        // A bare name (not a flag/known command) is shorthand for "attach that
        // session, creating it if needed" - e.g. `ut work`.
        Some(name) if !name.starts_with('-') => session::up(&args),
        Some(other) => {
            eprintln!("uniterm: unknown option '{other}'");
            help::print_help();
            2
        }
    };
    output::finish(rc)
}

fn terminal_safe(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control() && *character != '\u{7f}')
        .collect()
}

fn project_socket(args: &[String]) -> Result<(PathBuf, Vec<String>), String> {
    let mut workspace = std::env::var_os("UNITERM_SOCKET").map(PathBuf::from);
    let mut rest = Vec::new();
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--workspace" || args[index] == "-w" {
            if let Some(name) = args.get(index + 1) {
                workspace = Some(checked_socket_path(name)?);
                index += 2;
                continue;
            }
        }
        rest.push(args[index].clone());
        index += 1;
    }
    Ok((
        workspace.unwrap_or_else(|| default_socket_path(&default_workspace())),
        rest,
    ))
}

fn resolve_pane_target(value: Option<&str>) -> Result<uniterm_core::PaneId, String> {
    let value = match value {
        Some("." | "current") | None => std::env::var("UNITERM_PANE_ID")
            .map_err(|_| "pane id is required outside a Uniterm Pane".to_string())?,
        Some(value) => value.to_string(),
    };
    value
        .parse::<u64>()
        .map(uniterm_core::PaneId)
        .map_err(|_| format!("invalid Pane id '{value}'"))
}

fn resolve_hierarchy_location(
    socket: &Path,
    project_value: &str,
    tab_value: &str,
) -> Result<(uniterm_core::ProjectId, String, u32), String> {
    let (_, panes) = uniterm_client::pane_list(socket)
        .map_err(|error| format!("could not list Workspace Panes: {error}"))?;
    let project = project_value
        .parse::<u64>()
        .ok()
        .map(uniterm_core::ProjectId)
        .filter(|id| panes.iter().any(|pane| pane.project == *id))
        .or_else(|| {
            panes
                .iter()
                .find(|pane| pane.project_name.eq_ignore_ascii_case(project_value))
                .map(|pane| pane.project)
        })
        .ok_or_else(|| format!("unknown Project '{project_value}'"))?;
    let project_name = panes
        .iter()
        .find(|pane| pane.project == project)
        .map(|pane| pane.project_name.clone())
        .ok_or_else(|| format!("Project {} has no live Panes", project.0))?;

    if let Ok(tab) = tab_value.parse::<u32>() {
        if tab != 0
            && panes
                .iter()
                .any(|pane| pane.project == project && pane.tab == tab)
        {
            return Ok((project, project_name, tab));
        }
    }
    let mut matching_tabs: Vec<u32> = panes
        .iter()
        .filter(|pane| pane.project == project && pane.tab_name.eq_ignore_ascii_case(tab_value))
        .map(|pane| pane.tab)
        .collect();
    matching_tabs.sort_unstable();
    matching_tabs.dedup();
    match matching_tabs.as_slice() {
        [tab] => Ok((project, project_name, *tab)),
        [] => Err(format!(
            "no Tab '{tab_value}' in Project '{project_name}'"
        )),
        _ => Err(format!(
            "Tab name '{tab_value}' is ambiguous in Project '{project_name}'; use its 1-based ordinal"
        )),
    }
}

/// Stdin avoids shell interpolation and preserves multiline prompts verbatim.
fn prompt_text(value: &str) -> Result<String, std::io::Error> {
    if value == "--stdin" {
        use std::io::Read as _;
        let mut text = String::new();
        std::io::stdin()
            .take(256 * 1024 + 1)
            .read_to_string(&mut text)?;
        if text.len() > 256 * 1024 {
            return Err(std::io::Error::other("prompt exceeds 256 KiB"));
        }
        Ok(text)
    } else {
        Ok(value.to_string())
    }
}

fn wait_timeout(args: &[String]) -> std::time::Duration {
    let seconds = args
        .iter()
        .position(|value| value == "--timeout")
        .and_then(|index| args.get(index + 1))
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(30);
    std::time::Duration::from_secs(seconds)
}

/// Raw input reports the invoking command and never adds a submit key.
fn send_keys(socket: &Path, pane: uniterm_core::PaneId, text: &str, command: &str) -> i32 {
    let bytes = text.as_bytes().to_vec();
    match uniterm_client::pane_send(socket, pane, bytes) {
        Ok(Some(true)) => 0,
        Ok(Some(false)) => {
            eprintln!(
                "uniterm {command}: Pane {} input queue is full; bytes dropped",
                pane.0
            );
            1
        }
        Ok(None) => {
            eprintln!("uniterm {command}: no Pane {}", pane.0);
            1
        }
        Err(error) => {
            eprintln!("uniterm {command}: {error}");
            1
        }
    }
}

/// The server knows the destination's paste mode; callers never guess keys.
fn paste_to_pane(
    socket: &std::path::Path,
    pane: uniterm_core::PaneId,
    text: &str,
    submit: bool,
) -> i32 {
    let text = match prompt_text(text) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("uniterm: {error}");
            return 1;
        }
    };
    match uniterm_client::control_request(
        socket,
        uniterm_proto::ControlCommand::PanePaste { pane, text, submit },
    ) {
        Ok(response) if response.error.is_some() => {
            eprintln!("uniterm: {}", response.error.unwrap().message);
            1
        }
        Ok(response) => match response.result {
            Some(uniterm_proto::ControlResult::PaneSent {
                found: true,
                accepted: true,
                ..
            }) => 0,
            _ => {
                eprintln!("uniterm: Pane missing or input refused; prompt was not queued");
                1
            }
        },
        Err(error) => {
            eprintln!("uniterm: {error}");
            1
        }
    }
}

/// Automation mutations report acceptance and stable identities without attaching.
fn control_mutation(
    socket: &std::path::Path,
    command: uniterm_proto::ControlCommand,
    print_id: bool,
) -> i32 {
    match uniterm_client::control_request(socket, command) {
        Ok(response) => match response.result {
            Some(uniterm_proto::ControlResult::Mutation {
                accepted: true, id, ..
            }) => {
                if let Some(id) = id.filter(|_| print_id) {
                    println!("{id}");
                }
                0
            }
            _ => {
                eprintln!(
                    "uniterm: {}",
                    response.error.map_or_else(
                        || "target missing or operation refused".into(),
                        |error| error.message
                    )
                );
                1
            }
        },
        Err(error) => {
            eprintln!("uniterm: {error}");
            1
        }
    }
}

fn cmd_files(args: &[String]) -> i32 {
    let (socket, args) = match project_socket(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("uniterm files: {error}");
            return 2;
        }
    };
    let sort = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["sort", "name"] => uniterm_proto::FileSort::Name,
        ["sort", "recency"] => uniterm_proto::FileSort::Recency,
        _ => {
            eprintln!("usage: ut files sort name|recency [--workspace NAME]");
            return 2;
        }
    };
    control_mutation(
        &socket,
        uniterm_proto::ControlCommand::FileSort { sort },
        false,
    )
}

fn cmd_switcher(args: &[String]) -> i32 {
    let (socket, args) = match project_socket(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("uniterm switcher: {error}");
            return 2;
        }
    };
    if !args.is_empty() {
        eprintln!("usage: ut switcher [--workspace NAME]");
        return 2;
    }
    control_mutation(&socket, uniterm_proto::ControlCommand::Switcher, false)
}
