//! Project selection, changes and worktrees.

use crate::{control_mutation, project_socket};
use std::path::{Path, PathBuf};

pub(super) fn resolve_project(
    projects: &[uniterm_proto::ProjectInfo],
    value: &str,
) -> Option<uniterm_core::ProjectId> {
    value
        .parse::<u64>()
        .ok()
        .map(uniterm_core::ProjectId)
        .filter(|id| projects.iter().any(|project| project.id == *id))
        .or_else(|| {
            projects
                .iter()
                .find(|project| project.name.eq_ignore_ascii_case(value))
                .map(|project| project.id)
        })
}

/// Manage Projects within a Workspace. Names or stable numeric ids are
/// accepted for switch, rename, directory, move, and remove.
pub(super) fn command(args: &[String]) -> i32 {
    let (sock, args) = match project_socket(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("uniterm project: {error}");
            return 2;
        }
    };
    if args.first().map(String::as_str) == Some("worktree") {
        return cmd_project_worktree(&sock, &args[1..]);
    }
    let request = match args.first().map(String::as_str) {
        None | Some("list" | "ls") => uniterm_proto::ClientMessage::WorkspaceState,
        Some("add" | "new") => {
            if args.len() > 4 || args.get(3).is_some_and(|flag| flag != "--background") {
                eprintln!("usage: ut project add NAME ROOT [--background] [-w Workspace]");
                return 2;
            }
            let (Some(name), Some(root)) = (args.get(1), args.get(2)) else {
                eprintln!(
                    "uniterm project add: usage: ut project add <name> <root> [-w Workspace]"
                );
                return 2;
            };
            let Ok(root) = std::fs::canonicalize(root) else {
                eprintln!("uniterm project add: root does not exist: {root}");
                return 1;
            };
            if !root.is_dir() {
                eprintln!(
                    "uniterm project add: root is not a directory: {}",
                    root.display()
                );
                return 1;
            }
            if args.iter().any(|value| value == "--background") {
                return control_mutation(
                    &sock,
                    uniterm_proto::ControlCommand::ProjectCreate {
                        name: name.clone(),
                        root: root.to_string_lossy().into_owned(),
                        background: true,
                    },
                    true,
                );
            }
            uniterm_proto::ClientMessage::ProjectCreate {
                name: name.clone(),
                root: root.to_string_lossy().into_owned(),
            }
        }
        Some(action @ ("switch" | "rename" | "directory" | "move" | "remove" | "metadata")) => {
            let Some(value) = args.get(1) else {
                eprintln!("uniterm project {action}: a Project name or id is required");
                return 2;
            };
            let Ok((_, _, projects)) = uniterm_client::workspace_request(
                &sock,
                uniterm_proto::ClientMessage::WorkspaceState,
            ) else {
                eprintln!(
                    "uniterm project: Workspace is not running at {}",
                    sock.display()
                );
                return 1;
            };
            let Some(project) = resolve_project(&projects, value) else {
                eprintln!("uniterm project {action}: unknown Project '{value}'");
                return 1;
            };
            match action {
                "switch" => uniterm_proto::ClientMessage::ProjectSwitch { project },
                "remove" => {
                    if projects
                        .iter()
                        .find(|item| item.id == project)
                        .is_some_and(|item| item.worktree.is_some())
                    {
                        eprintln!(
                            "uniterm project remove: use 'ut project worktree remove {value}' so Git can verify the worktree"
                        );
                        return 2;
                    }
                    // An explicit `ut project remove` is the operator's
                    // confirmation; the server still records the decision.
                    uniterm_proto::ClientMessage::ProjectRemove {
                        project,
                        confirmed: true,
                    }
                }
                "directory" => {
                    let Some(root) = args.get(2) else {
                        eprintln!("uniterm project directory: usage: ut project directory <project> <absolute-path|~/path>");
                        return 2;
                    };
                    uniterm_proto::ClientMessage::ProjectDirectory {
                        project,
                        root: root.clone(),
                    }
                }
                "rename" => {
                    let Some(name) = args.get(2) else {
                        eprintln!("uniterm project rename: a new name is required");
                        return 2;
                    };
                    uniterm_proto::ClientMessage::ProjectRename {
                        project,
                        name: name.clone(),
                    }
                }
                "move" => {
                    let direction = match args.get(2).map(String::as_str) {
                        Some("up") => uniterm_proto::ProjectMoveDirection::Up,
                        Some("down") => uniterm_proto::ProjectMoveDirection::Down,
                        Some("top") => uniterm_proto::ProjectMoveDirection::Top,
                        Some("bottom") => uniterm_proto::ProjectMoveDirection::Bottom,
                        _ => {
                            eprintln!(
                                "uniterm project move: usage: ut project move <project> <up|down|top|bottom>"
                            );
                            return 2;
                        }
                    };
                    uniterm_proto::ClientMessage::ProjectMove { project, direction }
                }
                "metadata" => {
                    let (Some(key), Some(value)) = (args.get(2), args.get(3)) else {
                        eprintln!("uniterm project metadata: usage: ut project metadata <project> <key> <value>");
                        return 2;
                    };
                    uniterm_proto::ClientMessage::ProjectMetadata {
                        project,
                        key: key.clone(),
                        value: value.clone(),
                    }
                }
                _ => unreachable!(),
            }
        }
        Some(other) => {
            eprintln!("uniterm project: unknown command '{other}'");
            return 2;
        }
    };
    match uniterm_client::workspace_request(&sock, request) {
        Ok((workspace, _, projects)) => {
            println!("Workspace {workspace}");
            for project in projects {
                let mark = if project.active { '*' } else { ' ' };
                println!(
                    "{mark} {}\t{}\t{} Tabs, {} panes{}",
                    project.id.0,
                    project.name,
                    project.tabs,
                    project.panes,
                    if project.attention > 0 {
                        format!(", {} need attention", project.attention)
                    } else {
                        String::new()
                    }
                );
                println!("    {}", project.root);
            }
            0
        }
        Err(error) => {
            eprintln!("uniterm project: {error}");
            1
        }
    }
}

fn cmd_project_worktree(sock: &Path, args: &[String]) -> i32 {
    use uniterm_proto::WorktreeOperation;

    let operation = match args.first().map(String::as_str) {
        None | Some("list" | "ls") if args.len() <= 1 => WorktreeOperation::List,
        Some("add") if (4..=5).contains(&args.len()) => {
            let mut path = PathBuf::from(&args[3]);
            if path.is_relative() {
                let Ok(current) = std::env::current_dir() else {
                    eprintln!("uniterm project worktree: could not resolve the current directory");
                    return 1;
                };
                path = current.join(path);
            }
            WorktreeOperation::Add {
                name: args[1].clone(),
                repository: args[2].clone(),
                path: path.to_string_lossy().into_owned(),
                base: args.get(4).cloned(),
            }
        }
        Some(action @ ("open" | "remove" | "cleanup")) => {
            let Some(value) = args.get(1) else {
                eprintln!("uniterm project worktree {action}: a Project name or id is required");
                return 2;
            };
            let Ok((_, _, projects)) = uniterm_client::workspace_request(
                sock,
                uniterm_proto::ClientMessage::WorkspaceState,
            ) else {
                eprintln!(
                    "uniterm project worktree: Workspace is not running at {}",
                    sock.display()
                );
                return 1;
            };
            let Some(project) = resolve_project(&projects, value) else {
                eprintln!("uniterm project worktree {action}: unknown Project '{value}'");
                return 1;
            };
            match action {
                "open" if args.len() == 2 => WorktreeOperation::Open { project },
                "cleanup" if args.len() == 2 => WorktreeOperation::Cleanup { project },
                "remove" => {
                    let force = args[2..].iter().any(|arg| arg == "--force");
                    let yes = args[2..].iter().any(|arg| arg == "--yes");
                    let valid = args[2..]
                        .iter()
                        .all(|arg| matches!(arg.as_str(), "--force" | "--yes"));
                    if !valid || force != yes {
                        eprintln!(
                            "uniterm project worktree remove: destructive removal requires both --force and --yes"
                        );
                        return 2;
                    }
                    WorktreeOperation::Remove { project, force }
                }
                _ => {
                    eprintln!("uniterm project worktree {action}: unexpected arguments");
                    return 2;
                }
            }
        }
        _ => {
            eprintln!(
                "uniterm project worktree: usage:\n  ut project worktree list\n  ut project worktree add NAME REPO PATH [BASE]\n  ut project worktree open PROJECT\n  ut project worktree remove PROJECT [--force --yes]\n  ut project worktree cleanup PROJECT"
            );
            return 2;
        }
    };

    match uniterm_client::worktree_request(sock, operation) {
        Ok(result) => {
            for item in &result.items {
                let state = match item.state {
                    uniterm_proto::WorktreeState::Active => "active",
                    uniterm_proto::WorktreeState::Missing => "missing",
                    uniterm_proto::WorktreeState::Prunable => "prunable",
                };
                let dirty = if item.dirty { ", dirty" } else { "" };
                println!(
                    "{}\t{}\t{}{}\n    {}\n    repository: {}",
                    item.registration.project.0,
                    item.registration.project_name,
                    state,
                    dirty,
                    item.registration.path,
                    item.registration.repository
                );
                println!(
                    "    branch: {}\thead: {}",
                    item.current_branch
                        .as_deref()
                        .unwrap_or(&item.registration.branch),
                    item.head
                        .as_deref()
                        .unwrap_or(&item.registration.created_head)
                );
            }
            if let Some(error) = result.error {
                eprintln!("uniterm project worktree: {error}");
            }
            if result.accepted {
                0
            } else {
                1
            }
        }
        Err(error) => {
            eprintln!("uniterm project worktree: {error}");
            1
        }
    }
}
