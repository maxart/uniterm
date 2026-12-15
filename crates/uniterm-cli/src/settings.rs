//! Configuration checks and privacy controls.

use crate::workspace::{checked_socket_path, lock_stopped_workspace};
use std::path::PathBuf;

pub(super) fn config(args: &[String]) -> i32 {
    if args.first().map(String::as_str) != Some("check") || args.len() > 2 {
        eprintln!("uniterm config: usage: ut config check [PATH]");
        return 2;
    }
    let path = args
        .get(1)
        .map(PathBuf::from)
        .or_else(uniterm_server::server::config_path);
    let Some(path) = path else {
        eprintln!("uniterm config check: HOME and XDG_CONFIG_HOME are unset");
        return 1;
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            println!(
                "{}: valid (file does not exist; defaults apply)",
                path.display()
            );
            return 0;
        }
        Err(error) => {
            eprintln!("uniterm config check: {}: {error}", path.display());
            return 1;
        }
    };
    let diagnostics = uniterm_core::Config::diagnostics(&text);
    if diagnostics.is_empty() {
        println!("{}: valid", path.display());
        return 0;
    }
    for diagnostic in &diagnostics {
        eprintln!(
            "{}:{}: {}",
            path.display(),
            diagnostic.line,
            diagnostic.message
        );
    }
    eprintln!("uniterm config check: {} error(s)", diagnostics.len());
    1
}

pub(super) fn privacy(args: &[String]) -> i32 {
    let result = match args {
        [verb, path] if verb == "keygen" => {
            uniterm_server::privacy::generate_key(PathBuf::from(path).as_path())
                .map_err(|e| e.to_string())
        }
        [verb, name] if verb == "status" => {
            if let Err(e) = uniterm_proto::validate_workspace_name(name) {
                eprintln!("{e}");
                return 2;
            }
            println!(
                "{}",
                if uniterm_server::privacy::is_protected(name) {
                    "encrypted; external key required"
                } else {
                    "local owner-only files; not encrypted"
                }
            );
            return 0;
        }
        [verb, name, key_file] if verb == "protect" => {
            let socket = match checked_socket_path(name) {
                Ok(socket) => socket,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            let _claim = match lock_stopped_workspace(name, &socket) {
                Ok(claim) => claim,
                Err(e) => {
                    eprintln!("{e}");
                    return 1;
                }
            };
            uniterm_server::privacy::protect(name, PathBuf::from(key_file).as_path())
                .map_err(|e| e.to_string())
        }
        _ => {
            eprintln!(
                "usage: ut privacy keygen KEY_FILE | status WORKSPACE | protect WORKSPACE KEY_FILE"
            );
            return 2;
        }
    };
    match result {
        Ok(()) => {
            println!("Done. Keep the external key backed up; set UNITERM_STATE_KEY_FILE to its path when opening protected Workspaces.");
            0
        }
        Err(error) => {
            eprintln!("uniterm privacy: {error}");
            1
        }
    }
}
