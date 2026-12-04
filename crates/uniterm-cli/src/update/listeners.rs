//! Compatibility with serving engines whose handoff refuses tracked web servers.
//! Use their Observatory inventory and the foreground process group read from
//! the Pane's PTY. A port number alone never identifies a process to stop.

use super::{activate_running, socket_identity, workspace_build, Report};
use crate::update::StopApproval;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uniterm_proto::{ControlCommand, ControlResult, DevServerEntry, PaneId};
use uniterm_server::dev_server::ListenerStop;

pub(super) const LEGACY_BLOCK: &str = "a development server or artifact observation is active";
pub(super) const TRACKED_BLOCK: &str =
    "the serving engine requires tracked development servers to stop";
const ARTIFACT_BLOCK: &str = "An artifact observation or an unlisted development server is still active. No listener was identified to stop. Let the operation finish, then run ut update again.";
type Identity = (u64, u64);

fn pane_session(socket: &Path, pane: PaneId) -> io::Result<u32> {
    let reply = uniterm_client::control_request(socket, ControlCommand::AgentHookContext { pane })?;
    if let Some(ControlResult::AgentHookContext {
        pane: observed,
        foreground_pid: Some(pid),
        ..
    }) = reply.result
    {
        if observed == pane && pid > 1 {
            // SAFETY: getsid inspects the foreground group leader read from the PTY.
            let session = unsafe { libc::getsid(pid) };
            if session > 1 {
                return Ok(session as u32);
            }
        }
    }
    Err(io::Error::other(
        "cannot identify the listener's Pane session",
    ))
}

struct Listener {
    entry: DevServerEntry,
    session: u32,
    stop: ListenerStop,
}

struct Workspace {
    index: usize,
    socket: PathBuf,
    identity: Identity,
    version: String,
    listeners: Vec<Listener>,
}

impl Workspace {
    fn check_owner(&self) -> io::Result<()> {
        if socket_identity(&self.socket)? != self.identity
            || workspace_build(&self.socket)?.is_none_or(|b| b.version != self.version)
        {
            return Err(io::Error::other(
                "the serving Workspace changed during the update",
            ));
        }
        Ok(())
    }

    fn stop(&self, stopped_ports: &mut Vec<u16>) -> io::Result<()> {
        self.check_owner()?;
        for listener in self.listeners.iter().filter(|l| l.stop.has_owners()) {
            let port = listener.entry.port;
            listener
                .stop
                .stop()
                .map_err(|error| io::Error::other(format!("port {port}: {error}")))?;
            stopped_ports.push(port);
        }
        Ok(())
    }

    fn validate(&self) -> io::Result<()> {
        self.check_owner()?;
        let current = uniterm_client::development_servers(&self.socket)?;
        if current.len() != self.listeners.len()
            || self.listeners.iter().any(|l| !current.contains(&l.entry))
        {
            return Err(io::Error::other("the list of development servers changed"));
        }
        for listener in &self.listeners {
            if pane_session(&self.socket, listener.entry.pane_id)? != listener.session {
                return Err(io::Error::other("the source Pane session changed"));
            }
            listener.stop.validate()?;
        }
        Ok(())
    }
}

fn confirm(approval: StopApproval, list: &str) -> io::Result<bool> {
    match approval {
        StopApproval::Granted => Ok(true),
        StopApproval::Skip => Ok(false),
        StopApproval::Ask => {
            // Only the foreground parent reads its terminal. EOF here revokes
            // consent if it exits while the human is considering the prompt.
            let mut parent = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
            serde_json::to_writer(&mut parent, list)?;
            parent.write_all(b"\n")?;
            let mut answer = [0];
            Ok(parent.read(&mut answer)? == 1 && answer == *b"Y")
        }
    }
}

pub(super) fn resolve(
    blocked: Vec<(usize, PathBuf, Identity)>,
    reports: &mut [Report],
    release: &str,
    downgrade: bool,
    progress: bool,
    approval: StopApproval,
) {
    if blocked.is_empty() {
        return;
    }
    let scan = crate::update::Progress::start(progress, "Identifying blocking development servers");
    let mut plans = Vec::new();
    let mut list = Vec::new();
    let mut can_stop = true;
    for (index, socket, identity) in blocked {
        let mut plan = Workspace {
            index,
            socket,
            identity,
            version: reports[index].version.clone().unwrap_or_default(),
            listeners: Vec::new(),
        };
        let prepare = || -> io::Result<Vec<Listener>> {
            plan.check_owner()?;
            uniterm_client::development_servers(&plan.socket)?
                .into_iter()
                .map(|entry| {
                    let session = pane_session(&plan.socket, entry.pane_id)?;
                    Ok(Listener {
                        stop: ListenerStop::for_update(session, entry.port)?,
                        entry,
                        session,
                    })
                })
                .collect()
        };
        match prepare() {
            Ok(listeners) => {
                for listener in listeners.iter().filter(|l| l.stop.has_owners()) {
                    let processes = listener
                        .stop
                        .processes()
                        .map(|(pid, name)| {
                            name.map_or_else(
                                || format!("PID {pid}"),
                                |name| {
                                    format!(
                                        "{} (PID {pid})",
                                        crate::terminal_safe(&name.to_string_lossy())
                                    )
                                },
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    list.push(format!(
                        "  {}: {} (Pane {}, port {}): {processes}",
                        crate::terminal_safe(&reports[index].workspace),
                        crate::terminal_safe(&listener.entry.label),
                        listener.entry.pane_id.0,
                        listener.entry.port
                    ));
                }
                plan.listeners = listeners;
                plans.push(plan);
            }
            Err(error) => {
                can_stop = false;
                reports[index].error = Some(format!(
                    "Could not verify all blocking listeners: {error}. No listeners were stopped. If another process now uses the port, stop that process yourself. Keep Web selected in the right sidebar and rerun ut update."
                ));
            }
        }
    }
    drop(scan);
    if !list.is_empty() {
        let approved = can_stop && confirm(approval, &list.join("\n")).unwrap_or(false);
        let no = if !can_stop {
            "Ownership of the complete listener list could not be verified."
        } else if approval == StopApproval::Skip {
            "Run ut update interactively, or use --stop-dev-servers to approve stopping all listed listeners."
        } else {
            "Stopping all listed development servers was declined or cancelled."
        };
        if !approved {
            plans.retain(|plan| {
                if !plan
                    .listeners
                    .iter()
                    .any(|listener| listener.stop.has_owners())
                {
                    return true;
                }
                let ports = plan
                    .listeners
                    .iter()
                    .map(|l| l.entry.port.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                reports[plan.index].error = Some(format!(
                    "{no} No development servers were stopped (ports {ports})."
                ));
                false
            });
        } else if let Err(error) = plans.iter().try_for_each(Workspace::validate) {
            for plan in &plans {
                reports[plan.index].error = Some(format!("Could not revalidate the complete listener list: {error}. No listeners were stopped."));
            }
            return;
        } else {
            let _progress = crate::update::Progress::start(
                progress,
                "Stopping the confirmed development servers",
            );
            // Collect the entire choice first. Signal all approved listeners
            // before waiting for any Workspace to clear its projection.
            plans.retain(|plan| {
                let report = &mut reports[plan.index];
                if let Err(error) = plan.stop(&mut report.stopped_dev_ports) {
                    report.error = Some(format!(
                        "The confirmed stop could not finish ({error}). Check the reported stopped ports before retrying."
                    ));
                    return false;
                }
                true
            });
        }
    }
    let blocked_names = plans
        .iter()
        .map(|p| crate::terminal_safe(&reports[p.index].workspace))
        .collect::<Vec<_>>()
        .join(", ");
    // Legacy engines remove a stale entry after three five-second probes,
    // armed only while Web is selected. Share a single wait across Workspaces.
    if plans.iter().any(|p| !p.listeners.is_empty()) {
        let _progress = crate::update::Progress::start(progress, &format!("Waiting for exited listeners to clear in {blocked_names} (keep Web selected in the right sidebar)"));
        let deadline = Instant::now() + Duration::from_secs(75);
        while Instant::now() < deadline
            && plans.iter().any(|p| {
                !p.listeners.is_empty()
                    && socket_identity(&p.socket).ok() == Some(p.identity)
                    && uniterm_client::development_servers(&p.socket)
                        .is_ok_and(|rows| !rows.is_empty())
            })
        {
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    for plan in plans {
        let report = &mut reports[plan.index];
        if plan.listeners.is_empty() && report.error.as_deref() == Some(LEGACY_BLOCK) {
            report.error = Some(ARTIFACT_BLOCK.into());
            continue;
        }
        let attempt = plan
            .check_owner()
            .and_then(|()| activate_running(&plan.socket, release, downgrade, progress));
        match attempt {
            Ok(mut result) => {
                result.workspace = report.workspace.clone();
                result.stopped_dev_ports = std::mem::take(&mut report.stopped_dev_ports);
                if matches!(result.error.as_deref(), Some(LEGACY_BLOCK | TRACKED_BLOCK)) {
                    let has_no_listeners = result.error.as_deref() == Some(LEGACY_BLOCK)
                        && uniterm_client::development_servers(&plan.socket)
                            .is_ok_and(|rows| rows.is_empty());
                    result.error = Some(if has_no_listeners {
                        ARTIFACT_BLOCK.into()
                    } else {
                        "The serving engine still lists a blocker. Open Web in the right sidebar so it can clear exited listeners, then run ut update again.".into()
                    });
                }
                *report = result;
            }
            Err(error) => report.error = Some(error.to_string()),
        }
    }
}
