//! Workspace catalog, default selection, rename, shutdown and removal.

use crate::session::{new_session, up};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::os::unix::fs::FileTypeExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use uniterm_proto::{
    configured_default_workspace, merge_default_workspace, validate_workspace_name,
};
use uniterm_server::server::{default_socket_path, socket_dir, WorkspaceLock};

pub(super) fn checked_socket_path(name: &str) -> Result<PathBuf, String> {
    validate_workspace_name(name)
        .map_err(|error| format!("invalid Workspace name '{name}': {error}"))?;
    Ok(default_socket_path(name))
}

pub(super) enum SocketHealth {
    Live {
        windows: u32,
        panes: u32,
    },
    /// The kernel proved that no listener is reachable at this pathname.
    Stale,
    /// Permission, timeout, protocol, and other failures do not prove death.
    Indeterminate(std::io::Error),
}

pub(super) fn probe_socket(path: &Path) -> SocketHealth {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return SocketHealth::Stale,
        Err(error) => return SocketHealth::Indeterminate(error),
        Ok(metadata) if !metadata.file_type().is_socket() => {
            return SocketHealth::Indeterminate(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "socket path is not a Unix socket",
            ));
        }
        Ok(_) => {}
    }
    classify_socket_query(uniterm_client::query_info(path))
}

fn classify_socket_query(query: std::io::Result<(u32, u32)>) -> SocketHealth {
    match query {
        Ok((windows, panes)) => SocketHealth::Live { windows, panes },
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            ) =>
        {
            SocketHealth::Stale
        }
        Err(error) => SocketHealth::Indeterminate(error),
    }
}

pub(super) fn indeterminate_socket_error(name: &str, error: &std::io::Error) -> String {
    format!(
        "Workspace '{name}' could not be verified ({error}); refusing to treat its socket as stale"
    )
}

pub(super) fn lock_stopped_workspace(name: &str, socket: &Path) -> Result<WorkspaceLock, String> {
    WorkspaceLock::acquire(socket).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AddrInUse {
            format!(
                "Workspace '{name}' is still owned by a running server, even though its socket is unavailable"
            )
        } else {
            format!("could not lock Workspace '{name}' for maintenance: {error}")
        }
    })
}

/// Resolve the Workspace used by CLI commands that omit a name. Invalid
/// hand-edited values are ignored so they can never become unsafe path keys.
pub(super) fn default_workspace() -> String {
    uniterm_server::server::config_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| configured_default_workspace(&text))
        .unwrap_or_else(|| "default".into())
}

fn save_default_workspace(name: &str) -> Result<(), String> {
    validate_workspace_name(name)
        .map_err(|error| format!("invalid Workspace name '{name}': {error}"))?;
    let path = uniterm_server::server::config_path()
        .ok_or_else(|| "HOME and XDG_CONFIG_HOME are unset".to_string())?;
    let parent = path
        .parent()
        .ok_or_else(|| "the config path has no parent directory".to_string())?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let merged = merge_default_workspace(&existing, name);
    let temporary = path.with_extension(format!("conf.{}.tmp", std::process::id()));
    let write = (|| -> std::io::Result<()> {
        use std::io::Write as _;

        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(merged.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)
    })();
    if write.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    write.map_err(|error| error.to_string())
}

fn follow_default_workspace_rename(old: &str, new: &str) {
    if default_workspace() == old {
        if let Err(error) = save_default_workspace(new) {
            eprintln!(
                "uniterm workspace rename: renamed the Workspace, but could not update the default: {error}"
            );
        }
    }
}

#[derive(Clone, Debug)]
struct ListedWorkspace {
    running: bool,
    projects: usize,
    tabs: usize,
    panes: u32,
}

/// Discover responsive Workspace servers once from the runtime socket
/// directory. Probing is strictly read-only: a timeout or permission failure
/// never proves that a listener is stale.
pub(super) fn running_workspace_sockets() -> Vec<(String, PathBuf, u32, u32)> {
    workspace_sockets()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(name, path)| match probe_socket(&path) {
            SocketHealth::Live { windows, panes } => Some((name, path, windows, panes)),
            _ => None,
        })
        .collect()
}

/// Discover local attach endpoints without connecting to control listeners or
/// starting stopped Workspaces. Callers decide how to report probe failures.
pub(super) fn workspace_sockets() -> std::io::Result<Vec<(String, PathBuf)>> {
    let entries = match std::fs::read_dir(socket_dir()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut workspaces = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("sock")
            || !entry.file_type()?.is_socket()
        {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        // A Workspace may itself be named "test.control". Its own control
        // listener distinguishes its attach socket from a control endpoint.
        if validate_workspace_name(name).is_err()
            || (name.ends_with(".control") && !path.with_extension("control.sock").exists())
        {
            continue;
        }
        workspaces.push((name.to_owned(), path));
    }
    workspaces.sort();
    Ok(workspaces)
}

/// `uniterm ls` - list responsive and stopped Workspaces without mutating
/// socket state.
pub(super) fn ls() -> i32 {
    let mut workspaces: BTreeMap<String, ListedWorkspace> =
        uniterm_server::workspace_catalog::list()
            .into_iter()
            .map(|(name, definition)| {
                (
                    name,
                    ListedWorkspace {
                        running: false,
                        projects: definition.projects.len(),
                        tabs: definition.tab_count(),
                        panes: 0,
                    },
                )
            })
            .collect();
    for (name, path, windows, panes) in running_workspace_sockets() {
        let projects =
            uniterm_client::workspace_request(&path, uniterm_proto::ClientMessage::WorkspaceState)
                .map(|(_, _, items)| items.len())
                .unwrap_or(0);
        workspaces.insert(
            name,
            ListedWorkspace {
                running: true,
                projects,
                tabs: windows as usize,
                panes,
            },
        );
    }
    print_workspaces(&workspaces)
}

fn print_workspaces(workspaces: &BTreeMap<String, ListedWorkspace>) -> i32 {
    if workspaces.is_empty() {
        println!("no Workspaces");
        return 0;
    }
    for (name, workspace) in workspaces {
        let project_label = if workspace.projects == 1 {
            "Project"
        } else {
            "Projects"
        };
        let tab_label = if workspace.tabs == 1 { "Tab" } else { "Tabs" };
        if workspace.running {
            let pane_label = if workspace.panes == 1 {
                "pane"
            } else {
                "panes"
            };
            println!(
                "{name}\trunning, {} {project_label}, {} {tab_label}, {} {pane_label}",
                workspace.projects, workspace.tabs, workspace.panes
            );
        } else {
            println!(
                "{name}\tstopped, {} {project_label}, {} {tab_label}",
                workspace.projects, workspace.tabs
            );
        }
    }
    0
}

/// Manage the top-level Workspace catalog. A Workspace is one durable server
/// and remains compatible with the historical `new-session` command.
pub(super) fn command(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        None | Some("list" | "ls") => ls(),
        Some("default" | "set-default") => {
            let Some(name) = args.get(1) else {
                println!("{}", default_workspace());
                return 0;
            };
            if args.len() != 2 {
                eprintln!("uniterm workspace default: usage: ut workspace default [name]");
                return 2;
            }
            match save_default_workspace(name) {
                Ok(()) => {
                    println!("uniterm: default Workspace is now '{name}'");
                    0
                }
                Err(error) => {
                    eprintln!("uniterm workspace default: {error}");
                    1
                }
            }
        }
        Some("new") => new_session(&args[1..]),
        Some("switch" | "attach") => up(&args[1..]),
        Some("stop" | "remove" | "kill") => kill(&args[1..]),
        Some("forget") => cmd_forget(&args[1..]),
        Some("rename") => {
            let Some(old) = args.get(1) else {
                eprintln!("uniterm workspace rename: usage: ut workspace rename <old> <new>");
                return 2;
            };
            let Some(new) = args.get(2) else {
                eprintln!("uniterm workspace rename: usage: ut workspace rename <old> <new>");
                return 2;
            };
            let socket = match checked_socket_path(old) {
                Ok(socket) => socket,
                Err(error) => {
                    eprintln!("uniterm workspace rename: {error}");
                    return 2;
                }
            };
            if let Err(error) = validate_workspace_name(new) {
                eprintln!("uniterm workspace rename: invalid Workspace name '{new}': {error}");
                return 2;
            }
            match probe_socket(&socket) {
                SocketHealth::Live { .. } => {
                    match uniterm_client::workspace_request(
                        &socket,
                        uniterm_proto::ClientMessage::RenameSession { name: new.clone() },
                    ) {
                        Ok((name, _, _)) => {
                            follow_default_workspace_rename(old, &name);
                            println!("uniterm: renamed Workspace '{old}' to '{name}'");
                            0
                        }
                        Err(error) => {
                            eprintln!("uniterm workspace rename: {error}");
                            1
                        }
                    }
                }
                SocketHealth::Indeterminate(error) => {
                    eprintln!(
                        "uniterm workspace rename: {}",
                        indeterminate_socket_error(old, &error)
                    );
                    1
                }
                SocketHealth::Stale if !uniterm_server::workspace_catalog::exists(old) => {
                    eprintln!("uniterm workspace rename: no Workspace '{old}'");
                    1
                }
                SocketHealth::Stale if workspace_present(new) => {
                    eprintln!("uniterm workspace rename: Workspace '{new}' already exists");
                    1
                }
                SocketHealth::Stale => {
                    let _old_lock = match lock_stopped_workspace(old, &socket) {
                        Ok(lock) => lock,
                        Err(error) => {
                            eprintln!("uniterm workspace rename: {error}");
                            return 1;
                        }
                    };
                    let new_socket = default_socket_path(new);
                    let _new_lock = match lock_stopped_workspace(new, &new_socket) {
                        Ok(lock) => lock,
                        Err(error) => {
                            eprintln!("uniterm workspace rename: {error}");
                            return 1;
                        }
                    };
                    match move_stopped_workspace(old, new) {
                        Ok(outcome) => {
                            // The Workspace answers to the new name either way.
                            follow_default_workspace_rename(old, new);
                            match outcome {
                                StoppedMove::Complete => {
                                    println!(
                                        "uniterm: renamed stopped Workspace '{old}' to '{new}'"
                                    );
                                    0
                                }
                                StoppedMove::Unfinished(error) => {
                                    eprintln!("uniterm workspace rename: {error}");
                                    1
                                }
                            }
                        }
                        Err(error) => {
                            eprintln!("uniterm workspace rename: {error}");
                            1
                        }
                    }
                }
            }
        }
        Some(other) => {
            eprintln!("uniterm workspace: unknown command '{other}'");
            2
        }
    }
}

pub(super) fn workspace_present(name: &str) -> bool {
    let Ok(socket) = checked_socket_path(name) else {
        return false;
    };
    std::fs::symlink_metadata(&socket).is_ok()
        || uniterm_server::persist::exists(name)
        || uniterm_server::eventlog::exists(name)
        || uniterm_server::workspace_catalog::exists(name)
}

/// How a stopped Workspace's move ended once every file reached `new`.
pub(super) enum StoppedMove {
    Complete,
    /// The Workspace is `new`, but the old name could not be released; the
    /// caller must not report plain success or reuse the old name.
    Unfinished(String),
}

/// Move every durable file of a stopped Workspace to `new`, or leave them all
/// under `old`. The caller holds the maintenance lock of both names.
///
/// The Inbox is sealed apart from the event stream, so a move that stops
/// part-way would leave saved messages under a name nothing else uses. A
/// failed step therefore returns the earlier ones to `old`, where a retry
/// finds the whole Workspace again; a return that fails too is reported.
pub(super) fn move_stopped_workspace(old: &str, new: &str) -> Result<StoppedMove, String> {
    use uniterm_server::{eventlog, persist, privacy, workspace_catalog};
    // Checked again under both locks: a rename replaces a file silently.
    if persist::exists(new) || eventlog::exists(new) || workspace_catalog::exists(new) {
        return Err(format!("Workspace '{new}' already has saved state"));
    }
    // The preflight shared with a live rename: an occupied destination Inbox,
    // protection metadata left at the destination, or an unfinished
    // protection migration of the source refuses before anything moves.
    privacy::verify_rename(old, new)
        .map_err(|error| format!("cannot move Workspace '{old}' to '{new}': {error}"))?;
    type Move = fn(&str, &str) -> std::io::Result<()>;
    const INBOX: usize = 0;
    const EVENT_LOG: usize = 2;
    let steps: [(&str, bool, Move); 4] = [
        ("Inbox", true, privacy::rename_inbox),
        ("snapshot", persist::exists(old), persist::rename),
        ("event log", eventlog::exists(old), eventlog::rename),
        ("definition", true, workspace_catalog::rename),
    ];
    for (index, (label, present, step)) in steps.iter().enumerate() {
        if !present {
            continue;
        }
        let Err(error) = step(old, new) else {
            continue;
        };
        // A reported failure may still have moved its own file. The event log
        // publishes its new name before its final cleanup, and the Inbox
        // reports a sync failure it could not undo; returning an Inbox that
        // never left is a no-op.
        let stream = |name: &str| persist::snapshot_path(name).with_extension("log");
        let moved = index == INBOX
            || (index == EVENT_LOG && !stream(old).is_file() && stream(new).is_file());
        let mut failures = steps[..index + usize::from(moved)]
            .iter()
            .rev()
            .filter(|(_, present, _)| *present)
            .filter_map(|(label, _, step)| {
                step(new, old)
                    .err()
                    .map(|error| format!("{label}: {error}"))
            })
            .collect::<Vec<_>>();
        if failures.is_empty() {
            // The preflight found no marker at `new`, so one there now was
            // copied for this move; left behind it would refuse the retry.
            if let Err(error) = privacy::finish_rename(new, old) {
                failures.push(format!("protection marker: {error}"));
            }
        }
        return Err(if failures.is_empty() {
            format!("could not move the Workspace {label}: {error}; it is still '{old}'")
        } else {
            format!(
                "could not move the Workspace {label}: {error}; returning it to '{old}' also failed ({}), so part of it remains under '{new}'",
                failures.join("; ")
            )
        });
    }
    // Only a complete move releases the old name's protection metadata.
    Ok(match privacy::finish_rename(old, new) {
        Ok(()) => StoppedMove::Complete,
        Err(error) => StoppedMove::Unfinished(format!(
            "Workspace '{old}' is now '{new}', but the name '{old}' could not be released: {error}"
        )),
    })
}

/// Wait until server teardown and its final persistence flush have completed.
fn wait_for_workspace_stop(socket: &Path) -> Result<(), String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while socket.exists() {
        if std::time::Instant::now() >= deadline {
            return Err("did not stop within 5 seconds".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    Ok(())
}

fn stop_workspace(socket: &Path) -> Result<(), String> {
    uniterm_client::kill_server(socket).map_err(|error| error.to_string())?;
    wait_for_workspace_stop(socket)
}

/// Stop every running server while retaining lightweight definitions.
fn cmd_stop_all() -> i32 {
    let mut workspaces = running_workspace_sockets();
    if workspaces.is_empty() {
        println!("uniterm: no running Workspaces to stop");
        return 0;
    }

    // Signal every server first so their shutdown work can proceed together.
    // If this command runs inside Uniterm, stop its owning server last so that
    // server cannot kill the command before every peer has been signalled.
    if let Some(current) = std::env::var_os("UNITERM_SOCKET").map(PathBuf::from) {
        workspaces.sort_by_key(|(_, socket, _, _)| socket == &current);
    }
    let mut stopping = Vec::new();
    let mut failures = Vec::new();
    for (name, socket, _, _) in workspaces {
        match uniterm_client::kill_server(&socket) {
            Ok(()) => stopping.push((name, socket)),
            Err(error) => failures.push((name, error.to_string())),
        }
    }
    let mut stopped = 0;
    for (name, socket) in stopping {
        match wait_for_workspace_stop(&socket) {
            Ok(()) => stopped += 1,
            Err(error) => failures.push((name, error)),
        }
    }

    if stopped > 0 {
        let label = if stopped == 1 {
            "Workspace"
        } else {
            "Workspaces"
        };
        println!("uniterm: stopped {stopped} {label}");
    }
    for (name, error) in &failures {
        eprintln!("uniterm workspace stop: Workspace '{name}': {error}");
    }
    if failures.is_empty() {
        0
    } else {
        1
    }
}

/// `uniterm workspace stop [name|--all]` - stop one or every server while
/// retaining lightweight Workspace definitions.
pub(super) fn kill(args: &[String]) -> i32 {
    if args == ["--all"] {
        return cmd_stop_all();
    }
    let fallback = default_workspace();
    let name = args.first().map(String::as_str).unwrap_or(&fallback);
    let sock = match checked_socket_path(name) {
        Ok(socket) => socket,
        Err(error) => {
            eprintln!("uniterm workspace stop: {error}");
            return 2;
        }
    };
    if !sock.exists() {
        if uniterm_server::workspace_catalog::exists(name) {
            println!("uniterm: Workspace '{name}' is already stopped");
            return 0;
        }
        eprintln!("uniterm workspace stop: no Workspace '{name}'");
        return 1;
    }
    match stop_workspace(&sock) {
        Ok(()) => {
            println!("uniterm: stopped Workspace '{name}'");
            0
        }
        Err(e) => {
            eprintln!("uniterm workspace stop: {e}");
            1
        }
    }
}

pub(super) fn remembered_workspace_names() -> BTreeSet<String> {
    uniterm_server::workspace_catalog::list_names()
        .into_iter()
        .chain(uniterm_server::persist::list_names())
        .chain(uniterm_server::eventlog::list_names())
        .collect()
}

fn forget_stopped_workspace(name: &str) -> Result<bool, String> {
    let socket = checked_socket_path(name)?;
    match probe_socket(&socket) {
        SocketHealth::Live { .. } => {
            return Err(format!(
                "Workspace '{name}' is running; stop it first with `ut workspace stop {name}`"
            ));
        }
        SocketHealth::Stale => {}
        SocketHealth::Indeterminate(error) => {
            return Err(indeterminate_socket_error(name, &error));
        }
    }
    let _workspace_lock = lock_stopped_workspace(name, &socket)?;
    let existed = uniterm_server::workspace_catalog::exists(name)
        || uniterm_server::persist::exists(name)
        || uniterm_server::eventlog::exists(name);
    if !existed {
        return Ok(false);
    }
    if std::fs::symlink_metadata(&socket).is_ok_and(|metadata| metadata.file_type().is_socket()) {
        let _ = std::fs::remove_file(socket);
    }
    uniterm_server::workspace_catalog::delete(name).map_err(|error| error.to_string())?;
    uniterm_server::persist::delete(name);
    uniterm_server::eventlog::delete(name).map_err(|error| error.to_string())?;
    uniterm_server::privacy::forget(name).map_err(|error| error.to_string())?;
    Ok(true)
}

/// Permanently remove every stopped Workspace and recovery artifact. Refuse
/// the entire operation if any server is still running.
fn cmd_forget_all() -> i32 {
    let running = running_workspace_sockets();
    if !running.is_empty() {
        let names = running
            .iter()
            .map(|(name, _, _, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!(
            "uniterm workspace forget: running Workspaces found ({names}); stop them first with `ut workspace stop --all`"
        );
        return 1;
    }

    let names = remembered_workspace_names();
    if names.is_empty() {
        println!("uniterm: no stopped Workspaces to forget");
        return 0;
    }
    let mut forgotten = 0;
    let mut failures = Vec::new();
    for name in names {
        match forget_stopped_workspace(&name) {
            Ok(true) => forgotten += 1,
            Ok(false) => {}
            Err(error) => failures.push(error),
        }
    }
    if forgotten > 0 {
        let label = if forgotten == 1 {
            "Workspace"
        } else {
            "Workspaces"
        };
        println!("uniterm: forgot {forgotten} {label}");
    }
    for error in &failures {
        eprintln!("uniterm workspace forget: {error}");
    }
    if failures.is_empty() {
        0
    } else {
        1
    }
}

/// Permanently remove a stopped Workspace definition and any stale crash
/// recovery artifacts. Running Workspaces must be stopped explicitly first.
fn cmd_forget(args: &[String]) -> i32 {
    if args == ["--all"] {
        return cmd_forget_all();
    }
    let Some(name) = args.first().map(String::as_str) else {
        eprintln!("uniterm workspace forget: usage: ut workspace forget <name|--all>");
        return 2;
    };
    match forget_stopped_workspace(name) {
        Ok(true) => {
            println!("uniterm: forgot Workspace '{name}'");
            0
        }
        Ok(false) => {
            eprintln!("uniterm workspace forget: no Workspace '{name}'");
            1
        }
        Err(error) => {
            eprintln!("uniterm workspace forget: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambiguous_query_failures_are_not_classified_as_stale() {
        assert!(matches!(
            classify_socket_query(Err(std::io::Error::from(
                std::io::ErrorKind::PermissionDenied
            ))),
            SocketHealth::Indeterminate(_)
        ));
        assert!(matches!(
            classify_socket_query(Err(std::io::Error::from(std::io::ErrorKind::TimedOut))),
            SocketHealth::Indeterminate(_)
        ));
        assert!(matches!(
            classify_socket_query(Err(std::io::Error::from(
                std::io::ErrorKind::ConnectionRefused
            ))),
            SocketHealth::Stale
        ));
    }

    #[test]
    fn default_workspace_config_uses_the_last_valid_assignment() {
        let text = "default-workspace = Personal\ndefault-workspace = Work # current\n";
        assert_eq!(configured_default_workspace(text).as_deref(), Some("Work"));
        assert_eq!(
            configured_default_workspace("default-workspace = ../bad"),
            None
        );
    }

    #[test]
    fn setting_default_workspace_preserves_other_config_and_deduplicates() {
        let existing = "# personal\ntheme = nord\ndefault-workspace = Old\nsidebar = true\ndefault-workspace = Older\n";
        let merged = merge_default_workspace(existing, "Work");
        assert!(merged.contains("# personal\n"));
        assert!(merged.contains("theme = nord\n"));
        assert!(merged.contains("sidebar = true\n"));
        assert_eq!(merged.matches("default-workspace =").count(), 1);
        assert_eq!(
            configured_default_workspace(&merged).as_deref(),
            Some("Work")
        );
    }
}
