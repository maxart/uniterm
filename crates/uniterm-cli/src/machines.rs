//! Saved SSH Server commands. Client-local profiles never retarget a command
//! issued in a Pane; remote control always names its own SSH target explicitly.
use uniterm_client::machines::{catalog_path, discover, list_at, select, update_at};
use uniterm_core::machine::{canonical_color, validate_color, MachineEvent, MachineProfile};

pub(super) fn cmd(args: &[String]) -> i32 {
    match run(args) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("uniterm machine: {error}");
            1
        }
    }
}
fn run(args: &[String]) -> std::io::Result<i32> {
    let path = catalog_path()?;
    let mut args = args.to_vec();
    let json = args.iter().any(|arg| arg == "--json");
    args.retain(|arg| arg != "--json");
    let verb = args.first().map(String::as_str).unwrap_or("list");
    match verb {
        "list" if args.len() <= 1 => {
            let profiles = list_at(&path)?;
            if json {
                println!("{}", serde_json::to_string(&profiles)?);
            } else if profiles.is_empty() {
                println!("No saved Servers. Use ut machine add LABEL SSH_TARGET [WORKSPACE]");
            } else {
                for p in profiles {
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        p.id,
                        p.label,
                        p.target,
                        p.workspace,
                        if p.enabled { "enabled" } else { "disabled" }
                    );
                }
            }
        }
        "add" if args.len() >= 3 => {
            let has_workspace = args.get(3).is_some_and(|arg| !arg.starts_with("--"));
            let profiles = update_at(&path, |_, next| {
                let mut profile = MachineProfile {
                    id: next,
                    label: args[1].clone(),
                    target: args[2].clone(),
                    workspace: if has_workspace {
                        args[3].clone()
                    } else {
                        "default".into()
                    },
                    enabled: true,
                    icon: None,
                    color: None,
                };
                profile_options(&mut profile, &args[3 + usize::from(has_workspace)..], false)?;
                Ok(MachineEvent::Saved(profile))
            })?;
            let profile = profiles.last().unwrap();
            if json {
                println!("{}", serde_json::to_string(profile)?);
            } else {
                println!("Saved Server {} ({})", profile.id, profile.label);
            }
        }
        "edit" if args.len() >= 4 => {
            let mut edited = None;
            update_at(&path, |profiles, _| {
                let mut profile = select(profiles, &args[1])?.clone();
                profile_options(&mut profile, &args[2..], true)?;
                edited = Some(profile.clone());
                Ok(MachineEvent::Saved(profile))
            })?;
            if json {
                println!("{}", serde_json::to_string(&edited)?);
            }
        }
        "rename" if args.len() == 3 => {
            update_at(&path, |profiles, _| {
                let mut p = select(profiles, &args[1])?.clone();
                p.label = args[2].clone();
                Ok(MachineEvent::Saved(p))
            })?;
        }
        "enable" | "disable" | "remove" if args.len() == 2 => {
            update_at(&path, |profiles, _| {
                let mut p = select(profiles, &args[1])?.clone();
                if verb == "remove" {
                    Ok(MachineEvent::Removed(p.id))
                } else {
                    p.enabled = verb == "enable";
                    Ok(MachineEvent::Saved(p))
                }
            })?;
        }
        "status" | "sessions" if args.len() == 2 => {
            let profiles = list_at(&path)?;
            let p = select(&profiles, &args[1])?;
            if !p.enabled {
                return Err(std::io::Error::other("Server is disabled"));
            }
            let catalog = discover(&p.target)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({"server":p,"state":"reachable_snapshot","workspaces":catalog.workspaces})
                );
            } else {
                println!("{}: reachable snapshot", p.label);
                for w in catalog.workspaces {
                    println!(
                        "{}\t{}\t{} Projects\t{} Tabs\t{} Panes",
                        w.name,
                        if w.running { "running" } else { "stopped" },
                        w.projects,
                        w.windows,
                        w.panes
                    );
                }
            }
        }
        "connect" | "reconnect" if args.len() == 2 => {
            let profiles = list_at(&path)?;
            let p = select(&profiles, &args[1])?;
            if !p.enabled {
                return Err(std::io::Error::other("Server is disabled"));
            }
            return Ok(super::remote::connect_profile(p));
        }
        _ => {
            eprintln!("usage: ut machine list [--json] | add LABEL SSH_TARGET [WORKSPACE] [--icon GLYPH] [--color COLOR] | edit ID [--label LABEL] [--target TARGET] [--workspace NAME] [--icon GLYPH] [--color COLOR] | rename ID LABEL | enable|disable|remove ID | status|sessions ID [--json] | connect|reconnect ID");
            return Ok(2);
        }
    }
    Ok(0)
}

fn profile_options(
    profile: &mut MachineProfile,
    options: &[String],
    edit: bool,
) -> std::io::Result<()> {
    let mut options = options.iter();
    while let Some(key) = options.next() {
        let value = options
            .next()
            .ok_or_else(|| std::io::Error::other(format!("{key} requires a value")))?;
        match key.as_str() {
            "--icon" => profile.icon = (!value.is_empty()).then(|| value.clone()),
            "--color" => {
                if !value.is_empty() {
                    validate_color(value).map_err(std::io::Error::other)?;
                }
                profile.color = canonical_color(value);
            }
            "--label" if edit => profile.label = value.clone(),
            "--target" if edit => profile.target = value.clone(),
            "--workspace" if edit => profile.workspace = value.clone(),
            _ => {
                return Err(std::io::Error::other(format!(
                    "unknown Server option: {key}"
                )))
            }
        }
    }
    Ok(())
}

pub(super) fn catalog() -> i32 {
    #[derive(serde::Serialize)]
    struct Workspace {
        #[serde(flatten)]
        info: uniterm_proto::WorkspaceInfo,
        #[serde(skip_serializing_if = "Option::is_none")]
        project_list: Option<Vec<uniterm_proto::ProjectInfo>>,
    }
    let mut workspaces: std::collections::BTreeMap<_, _> =
        uniterm_server::workspace_catalog::list()
            .into_iter()
            .map(|(name, definition)| {
                let info = uniterm_proto::WorkspaceInfo {
                    name: name.clone(),
                    projects: definition.projects.len() as u32,
                    windows: definition.tab_count() as u32,
                    panes: 0,
                    running: false,
                };
                // A stopped Workspace has no connected Projects. The existing
                // summary remains available without starting or attaching to it.
                (
                    name,
                    Workspace {
                        info,
                        project_list: None,
                    },
                )
            })
            .collect();
    // Reserve half the 1 MiB discovery limit for Workspace summaries. If a
    // project list does not fit, ordinary discovery and connecting still work.
    let mut details_budget: usize = 512 * 1024;
    for (name, path, windows, panes) in super::running_workspace_sockets() {
        let project_list =
            uniterm_client::workspace_request(&path, uniterm_proto::ClientMessage::WorkspaceState)
                .ok()
                .filter(|(observed, _, _)| observed == &name)
                .map(|(_, _, projects)| projects);
        let projects = project_list.as_ref().map_or(0, |list| list.len() as u32);
        let project_list = project_list.filter(|list| {
            let mut remaining = details_budget;
            for project in list {
                let size = serde_json::to_vec(project).map_or(usize::MAX, |bytes| bytes.len() + 1);
                let Some(left) = remaining.checked_sub(size) else {
                    return false;
                };
                remaining = left;
            }
            details_budget = remaining;
            true
        });
        let info = uniterm_proto::WorkspaceInfo {
            name: name.clone(),
            projects,
            windows,
            panes,
            running: true,
        };
        workspaces.insert(name, Workspace { info, project_list });
    }
    println!(
        "{}",
        serde_json::json!({"protocol":uniterm_proto::WIRE_PROTOCOL_VERSION,"workspaces":workspaces.into_values().collect::<Vec<_>>() })
    );
    0
}
