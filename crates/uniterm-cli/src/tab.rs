//! Tab navigation, moves and prompts.

use crate::project::resolve_project;
use crate::{control_mutation, project_socket, prompt_text, resolve_hierarchy_location};
use std::path::Path;

pub(super) fn command(args: &[String]) -> i32 {
    let (socket, args) = match project_socket(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("uniterm tab: {error}");
            return 2;
        }
    };

    match args.first().map(String::as_str) {
        Some("move") => move_tab(&socket, args),
        Some("new") => create(&socket, &args),
        Some("paste" | "prompt" | "submit") => paste(&socket, &args),
        Some("close") => close(&socket, &args),
        Some("rename") => rename(&socket, &args),
        Some("focus" | "select") if args.len() == 3 => focus(&socket, &args),
        _ => {
            eprintln!(
                "uniterm tab: usage: ut tab focus <project> <tab> | tab new [project] | tab rename <project> <tab> <name> | tab move left|right [-w Workspace]"
            );
            2
        }
    }
}

fn move_tab(socket: &Path, mut args: Vec<String>) -> i32 {
    let background = args.iter().any(|arg| arg == "--background");
    args.retain(|arg| arg != "--background");
    if background && args.len() != 4 {
        eprintln!("uniterm tab move: --background requires PROJECT TAB left|right");
        return 2;
    }
    if args.len() == 4 {
        let (project, _, tab) = match resolve_hierarchy_location(socket, &args[1], &args[2]) {
            Ok(target) => target,
            Err(error) => {
                eprintln!("uniterm tab move: {error}");
                return 1;
            }
        };
        let direction = match args[3].as_str() {
            "left" | "previous" | "prev" => uniterm_proto::TabMoveDirection::Previous,
            "right" | "next" => uniterm_proto::TabMoveDirection::Next,
            _ => {
                eprintln!("usage: ut tab move PROJECT TAB left|right");
                return 2;
            }
        };
        return control_mutation(
            socket,
            uniterm_proto::ControlCommand::TabMove {
                project,
                tab,
                direction,
            },
            false,
        );
    }
    let direction = match args.get(1).map(String::as_str) {
        Some("left" | "previous" | "prev") if args.len() == 2 => {
            uniterm_proto::TabMoveDirection::Previous
        }
        Some("right" | "next") if args.len() == 2 => uniterm_proto::TabMoveDirection::Next,
        _ => {
            eprintln!("uniterm tab move: usage: ut tab move left|right [-w Workspace]");
            return 2;
        }
    };
    match uniterm_client::tab_move(socket, direction) {
        Ok(true) => 0,
        Ok(false) => {
            eprintln!("uniterm tab move: the active Project has only one Tab");
            1
        }
        Err(error) => {
            eprintln!("uniterm tab move: {error}");
            1
        }
    }
}

fn create(socket: &Path, args: &[String]) -> i32 {
    let background = args.iter().any(|value| value == "--background");
    let args: Vec<_> = args
        .iter()
        .filter(|value| value.as_str() != "--background")
        .collect();
    if args.len() > 2 {
        eprintln!("uniterm tab new: usage: ut tab new [project] [--background] [-w Workspace]");
        return 2;
    }
    let (active, projects) = match uniterm_client::workspace_request(
        socket,
        uniterm_proto::ClientMessage::WorkspaceState,
    ) {
        Ok((_, active, projects)) => (active, projects),
        Err(error) => {
            eprintln!("uniterm tab new: {error}");
            return 1;
        }
    };
    let project = match args.get(1) {
        Some(value) => match resolve_project(&projects, value) {
            Some(project) => project,
            None => {
                eprintln!("uniterm tab new: unknown Project '{value}'");
                return 1;
            }
        },
        None => active,
    };
    match uniterm_client::control_request(
        socket,
        uniterm_proto::ControlCommand::TabCreate {
            project,
            background,
        },
    ) {
        Ok(response) => match response.result {
            Some(uniterm_proto::ControlResult::Mutation {
                accepted: true,
                id: Some(ordinal),
                ..
            }) => {
                println!("{ordinal}");
                0
            }
            Some(_) => {
                eprintln!("uniterm tab new: the Tab was not created");
                1
            }
            None => {
                eprintln!(
                    "uniterm tab new: {}",
                    response
                        .error
                        .map_or("no result".to_string(), |error| error.message)
                );
                1
            }
        },
        Err(error) => {
            eprintln!("uniterm tab new: {error}");
            1
        }
    }
}

fn paste(socket: &Path, args: &[String]) -> i32 {
    let submit_only = args[0] == "submit";
    if args.len() != if submit_only { 3 } else { 4 } {
        eprintln!("usage: ut tab paste|prompt PROJECT TAB TEXT|--stdin; ut tab submit PROJECT TAB");
        return 2;
    }
    let (project, _, tab) = match resolve_hierarchy_location(socket, &args[1], &args[2]) {
        Ok(target) => target,
        Err(error) => {
            eprintln!("uniterm tab: {error}");
            return 1;
        }
    };
    let text = if submit_only {
        String::new()
    } else {
        match prompt_text(&args[3]) {
            Ok(text) => text,
            Err(error) => {
                eprintln!("uniterm tab: {error}");
                return 1;
            }
        }
    };
    control_mutation(
        socket,
        uniterm_proto::ControlCommand::TabPaste {
            project,
            tab,
            text,
            submit: args[0] != "paste",
        },
        false,
    )
}

fn close(socket: &Path, args: &[String]) -> i32 {
    if args.len() != 3 {
        eprintln!("usage: ut tab close PROJECT TAB [-w Workspace]");
        return 2;
    }
    let (project, _, tab) = match resolve_hierarchy_location(socket, &args[1], &args[2]) {
        Ok(target) => target,
        Err(error) => {
            eprintln!("uniterm tab close: {error}");
            return 1;
        }
    };
    control_mutation(
        socket,
        uniterm_proto::ControlCommand::TabClose { project, tab },
        false,
    )
}

fn rename(socket: &Path, args: &[String]) -> i32 {
    if args.len() != 4 {
        eprintln!("uniterm tab rename: usage: ut tab rename <project> <tab> <name> [-w Workspace]");
        return 2;
    }
    let (project, project_name, tab) = match resolve_hierarchy_location(socket, &args[1], &args[2])
    {
        Ok(location) => location,
        Err(error) => {
            eprintln!("uniterm tab rename: {error}");
            return 1;
        }
    };
    let name = args[3].trim().to_string();
    if name.is_empty() {
        eprintln!("uniterm tab rename: a non-empty name is required");
        return 2;
    }
    match uniterm_client::control_request(
        socket,
        uniterm_proto::ControlCommand::TabRename { project, tab, name },
    ) {
        Ok(response) => match response.result {
            Some(uniterm_proto::ControlResult::Mutation { accepted: true, .. }) => 0,
            Some(_) => {
                eprintln!("uniterm tab rename: no Tab {tab} in Project '{project_name}'");
                1
            }
            None => {
                eprintln!(
                    "uniterm tab rename: {}",
                    response
                        .error
                        .map_or("no result".to_string(), |error| error.message)
                );
                1
            }
        },
        Err(error) => {
            eprintln!("uniterm tab rename: {error}");
            1
        }
    }
}

fn focus(socket: &Path, args: &[String]) -> i32 {
    let (project, project_name, tab) = match resolve_hierarchy_location(socket, &args[1], &args[2])
    {
        Ok(location) => location,
        Err(error) => {
            eprintln!("uniterm tab focus: {error}");
            return 1;
        }
    };
    match uniterm_client::hierarchy_focus(socket, project, tab, None) {
        Ok(Some(_)) => 0,
        Ok(None) => {
            eprintln!("uniterm tab focus: no Tab {tab} in Project '{project_name}'");
            1
        }
        Err(error) => {
            eprintln!("uniterm tab focus: {error}");
            1
        }
    }
}
