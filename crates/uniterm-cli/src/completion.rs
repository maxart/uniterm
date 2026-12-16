//! Bash asks for local names on Tab. Never attach, probe a listener or replay
//! Workspace contents just to populate an interactive shell suggestion.
use std::collections::BTreeSet;
use std::os::unix::fs::FileTypeExt;

pub(super) const BASH: &str = include_str!("../../../completions/uniterm.bash");

fn socket_names() -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let Ok(entries) = std::fs::read_dir(super::socket_dir()) else {
        return names;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".sock"))
        else {
            continue;
        };
        // Only the main socket owns a Workspace lock. Control and scoped
        // endpoints share its directory and may themselves end in ".sock".
        if uniterm_proto::validate_workspace_name(name).is_ok()
            && entry.file_type().is_ok_and(|ty| ty.is_socket())
            && path.with_extension("lock").is_file()
        {
            names.insert(name.to_owned());
        }
    }
    names
}

pub(super) fn candidates(args: &[String]) -> i32 {
    let [kind] = args else { return 2 };
    let names = match kind.as_str() {
        "workspaces" | "sockets" | "stopped" => {
            let sockets = socket_names();
            match kind.as_str() {
                "sockets" => sockets,
                "stopped" => &super::remembered_workspace_names() - &sockets,
                _ => {
                    let mut names = super::remembered_workspace_names();
                    names.extend(sockets);
                    names
                }
            }
        }
        "servers" => {
            use uniterm_client::machines::{catalog_path, list_at};
            let Ok(profiles) = catalog_path().and_then(|path| list_at(&path)) else {
                return 1;
            };
            for profile in profiles {
                println!("{}", profile.id);
            }
            return 0;
        }
        _ => return 2,
    };
    for name in names {
        if uniterm_proto::validate_workspace_name(&name).is_ok() {
            println!("{name}");
        }
    }
    0
}
