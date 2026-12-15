//! Foreground and detached startup, attach and session switching.

use crate::migration::migrate_from_settings;
use crate::workspace::{
    checked_socket_path, default_workspace, indeterminate_socket_error, probe_socket,
    workspace_present, SocketHealth,
};
use crate::{agent_hook, remote, startup, update};
use std::path::{Path, PathBuf};

fn shell() -> String {
    shell_or_default(std::env::var("SHELL").ok(), cfg!(target_os = "android"))
}

fn shell_or_default(shell: Option<String>, android: bool) -> String {
    shell.unwrap_or_else(|| if android { "sh" } else { "/bin/sh" }.into())
}

/// `uniterm serve [name]` - bind the socket for `name` (the configured default
/// when omitted) and
/// run the user's shell in the pane. Foreground until the last pane exits.
pub(super) fn serve(args: &[String]) -> i32 {
    let fallback = default_workspace();
    let name = args.first().map(String::as_str).unwrap_or(&fallback);
    let sock = match checked_socket_path(name) {
        Ok(socket) => socket,
        Err(error) => {
            eprintln!("uniterm serve: {error}");
            return 2;
        }
    };
    update::enable_server_activation();
    agent_hook::auto_update_connectors();
    let notify = args.get(1).is_some_and(|arg| arg == "--startup-notify");
    if !notify {
        println!("uniterm: serving '{name}' at {}", sock.display());
        println!("uniterm: attach from another terminal with:  uniterm attach {name}");
    }
    let require_new = notify && args.get(2).is_some_and(|arg| arg == "--new-only");
    match uniterm_server::server::run_server_with_startup(&sock, &shell(), &[], require_new, || {
        if notify {
            startup::notify_ready()?;
            if std::env::var_os("UNITERM_DAEMON_LOG_DIR").is_some() {
                eprintln!("uniterm: Workspace {name:?} ready; shell={:?}", shell());
            }
        }
        Ok(())
    }) {
        Ok(()) => {
            if notify && std::env::var_os("UNITERM_DAEMON_LOG_DIR").is_some() {
                eprintln!("uniterm: Workspace {name:?} ended normally");
            }
            println!("uniterm: server process stopped");
            0
        }
        Err(e) => {
            eprintln!("uniterm serve: {e}");
            1
        }
    }
}

/// `uniterm attach [name]` - attach a client to the named server.
pub(super) fn attach(args: &[String]) -> i32 {
    let fallback = default_workspace();
    let name = args.first().map(String::as_str).unwrap_or(&fallback);
    let sock = match checked_socket_path(name) {
        Ok(socket) => socket,
        Err(error) => {
            eprintln!("uniterm attach: {error}");
            return 2;
        }
    };
    if !sock.exists() {
        eprintln!(
            "uniterm attach: no Workspace '{name}' at {} (start one with `uniterm workspace new {name}`)",
            sock.display()
        );
        return 1;
    }
    agent_hook::auto_update_connectors();
    attach_loop(sock, None, uniterm_client::AttachTerminal::default())
}

pub(super) fn attach_loop(
    mut sock: PathBuf,
    mut machine_error: Option<String>,
    mut terminal: uniterm_client::AttachTerminal,
) -> i32 {
    let mut open_workspaces = false;
    loop {
        let options = uniterm_client::AttachOptions {
            open_workspaces,
            machine_error: machine_error.take(),
            ..Default::default()
        };
        let mut candidate = None;
        match remote::attach(&mut terminal, &sock, options, &mut candidate) {
            Ok(uniterm_client::AttachOutcome::Machine(profile, origin)) => {
                sock = origin;
                match remote::run_remote(
                    &profile.target,
                    Some(&profile.workspace),
                    None,
                    Some(&sock),
                    Some(profile.id),
                    &mut terminal,
                    candidate,
                ) {
                    Ok(true) => {}
                    Ok(false) => return 0,
                    Err(error) => machine_error = Some(error.to_string()),
                }
            }
            Ok(uniterm_client::AttachOutcome::LocalMachine) => {}
            Ok(uniterm_client::AttachOutcome::Exit) => return 0,
            Ok(uniterm_client::AttachOutcome::ReviveWorkspace(name)) => {
                if let Err(error) = ensure_workspace_running(&name) {
                    terminal.release();
                    eprintln!("uniterm workspace switch: {error}");
                    return 1;
                }
                sock = match checked_socket_path(&name) {
                    Ok(socket) => socket,
                    Err(error) => {
                        terminal.release();
                        eprintln!("uniterm workspace switch: {error}");
                        return 1;
                    }
                };
                open_workspaces = false;
            }
            Ok(
                uniterm_client::AttachOutcome::RemoteWorkspace(_)
                | uniterm_client::AttachOutcome::RemoteUpdate(_),
            ) => {
                terminal.release();
                eprintln!("uniterm attach: remote Workspace handoff on a local socket");
                return 1;
            }
            Ok(uniterm_client::AttachOutcome::Update(current)) => {
                terminal.release();
                update::interactive(update::AttachTarget::Local(&current));
                sock = current;
                open_workspaces = false;
            }
            Ok(uniterm_client::AttachOutcome::MigrateDesktop) => {
                terminal.release();
                let handoff = match migrate_from_settings(&sock) {
                    Ok(handoff) => handoff,
                    Err(exit_code) => return exit_code,
                };
                sock = handoff.socket;
                open_workspaces = handoff.open_workspaces;
            }
            Err(e) => {
                terminal.release();
                eprintln!("uniterm attach: {e}");
                return 1;
            }
        }
    }
}

/// `ut [name]` - attach to `name`, creating the session first if it does not
/// exist yet. The zero-friction entry point: `ut work` just works.
pub(super) fn up(args: &[String]) -> i32 {
    let fallback = default_workspace();
    let name = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(String::as_str)
        .unwrap_or(&fallback);
    if let Err(error) = checked_socket_path(name) {
        eprintln!("uniterm: {error}");
        return 2;
    }
    match ensure_workspace_available(name) {
        Ok(_) => {}
        Err(error) => {
            eprintln!("uniterm: {error}");
            return 1;
        }
    }
    attach(&[name.to_string()])
}

/// Resolve one Workspace and start its detached server when necessary.
///
/// This is shared by the local zero-friction entry point and the SSH bridge so
/// a remote attach has the same create-or-attach behavior as `ut NAME`.
pub(super) fn ensure_workspace_available(name: &str) -> Result<PathBuf, String> {
    let sock = checked_socket_path(name)?;
    match probe_socket(&sock) {
        SocketHealth::Live { .. } => return Ok(sock),
        SocketHealth::Stale => {}
        SocketHealth::Indeterminate(error) => {
            return Err(indeterminate_socket_error(name, &error));
        }
    }
    let mut child = spawn_detached_server(name).map_err(|error| error.to_string())?;
    startup::wait_for_server(&mut child, name).map_err(|error| error.to_string())?;
    Ok(sock)
}

/// `uniterm new-session [-d] [name]` - start a detached server for `name` in the
/// background, then attach (unless `-d`).
pub(super) fn new_session(args: &[String]) -> i32 {
    let detached = args.iter().any(|a| a == "-d" || a == "--detach");
    let fallback = default_workspace();
    let name = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(String::as_str)
        .unwrap_or(&fallback);
    let sock = match checked_socket_path(name) {
        Ok(socket) => socket,
        Err(error) => {
            eprintln!("uniterm workspace new: {error}");
            return 2;
        }
    };
    match probe_socket(&sock) {
        SocketHealth::Live { .. } => {
            eprintln!("uniterm workspace new: Workspace '{name}' already exists");
            return if detached {
                1
            } else {
                attach(&[name.to_string()])
            };
        }
        SocketHealth::Stale => {}
        SocketHealth::Indeterminate(error) => {
            eprintln!(
                "uniterm workspace new: {}",
                indeterminate_socket_error(name, &error)
            );
            return 1;
        }
    }
    let mut child = match spawn_detached_server(name) {
        Ok(child) => child,
        Err(error) => {
            eprintln!("uniterm workspace new: {error}");
            return 1;
        }
    };
    if let Err(error) = startup::wait_for_server(&mut child, name) {
        eprintln!("uniterm workspace new: {error}");
        return 1;
    }
    if detached {
        println!("uniterm: started detached Workspace '{name}'");
        0
    } else {
        attach(&[name.to_string()])
    }
}

/// Re-exec `uniterm serve <name>` in its own session (setsid), detached from our
/// controlling terminal and stdio, so it survives this process exiting.
fn spawn_detached_server(name: &str) -> std::io::Result<std::process::Child> {
    spawn_detached_server_at(name, None)
}

fn spawn_detached_server_at(
    name: &str,
    cwd: Option<&std::path::Path>,
) -> std::io::Result<std::process::Child> {
    spawn_workspace_server(name, cwd, false)
}

pub(super) fn create_workspace(name: &str) -> std::io::Result<PathBuf> {
    let socket = checked_socket_path(name).map_err(std::io::Error::other)?;
    if workspace_present(name) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("Workspace already exists: {name}"),
        ));
    }
    let mut child = spawn_workspace_server(name, None, true)?;
    // The caller may be an attached client in raw mode, or an SSH bridge whose
    // peer is waiting: stay silent and never wait without a bound.
    startup::wait_for_new_server(&mut child, name, startup::CREATE_LIMIT)?;
    Ok(socket)
}

fn spawn_workspace_server(
    name: &str,
    cwd: Option<&Path>,
    require_new: bool,
) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.arg("serve")
        .arg(name)
        .arg("--startup-notify")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if require_new {
        cmd.arg("--new-only");
    }
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    uniterm_server::pty::prepare_process_spawn();
    // SAFETY: setsid in the forked child before exec is async-signal-safe and
    // only detaches the new process into its own session.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    cmd.spawn()
}

pub(super) fn start_detached_workspace(
    name: &str,
    cwd: Option<&std::path::Path>,
) -> Result<(), String> {
    checked_socket_path(name)?;
    let mut child = spawn_detached_server_at(name, cwd).map_err(|error| error.to_string())?;
    startup::wait_for_server(&mut child, name).map_err(|error| error.to_string())
}

pub(super) fn ensure_workspace_running(name: &str) -> Result<(), String> {
    let socket = checked_socket_path(name)?;
    match probe_socket(&socket) {
        SocketHealth::Live { .. } => return Ok(()),
        SocketHealth::Stale => {}
        SocketHealth::Indeterminate(error) => {
            return Err(indeterminate_socket_error(name, &error));
        }
    }
    if !uniterm_server::persist::exists(name) && !uniterm_server::workspace_catalog::exists(name) {
        return Err(format!("Workspace '{name}' is no longer available"));
    }
    start_detached_workspace(name, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_fallback_is_termux_compatible_without_changing_other_platforms() {
        assert_eq!(
            shell_or_default(Some("/custom/shell".into()), true),
            "/custom/shell"
        );
        assert_eq!(shell_or_default(None, true), "sh");
        assert_eq!(shell_or_default(None, false), "/bin/sh");
    }
}
