//! On-demand inventory for a serving or inaccessible Workspace.

use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;
use uniterm_core::PaneId;
use uniterm_proto::{ControlCommand, ControlResult, PaneInfo};
use uniterm_server::{eventlog, persist};

#[derive(Serialize)]
struct Row {
    #[serde(skip_serializing_if = "Option::is_none")]
    process: Option<uniterm_server::process_watch::inventory::PaneProcess>,
    pane_id: PaneId,
    project_id: Option<u64>,
    project: String,
    tab: Option<u32>,
    tab_name: String,
    focused: Option<bool>,
    agent: Option<String>,
    status: Option<String>,
    last_recorded_activity: Option<Activity>,
    last_terminal_input: Option<TerminalInput>,
}

#[derive(Serialize)]
struct TerminalInput {
    minute_start_unix_ms: u64,
    sequence: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    before_latest_start: bool,
}

#[derive(Clone, Serialize)]
struct Activity {
    sequence: u64,
    timestamp_ms: Option<u64>,
    event: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'static str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    before_latest_start: bool,
}

#[derive(Serialize)]
struct Inventory {
    workspace: String,
    source: &'static str,
    structural_sequence: Option<u64>,
    project_count: usize,
    tab_count: usize,
    panes: Vec<Row>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    remembered_tabs: Vec<RememberedTab>,
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct RememberedTab {
    project_id: u64,
    project: String,
    tab: usize,
    tab_name: String,
    pane_slots: usize,
}

fn catalog(name: &str, mut warnings: Vec<String>) -> io::Result<Inventory> {
    let definition =
        uniterm_server::workspace_catalog::inventory_definition(name)?.ok_or_else(|| {
            io::Error::other(format!(
                "{} No recoverable Pane inventory.",
                warnings.join(" ")
            ))
        })?;
    warnings.push("The catalog remembers anonymous layout slots. Pane IDs and agent bindings are unavailable.".into());
    let project_count = definition.projects.len();
    let mut remembered_tabs = Vec::new();
    for project in definition.projects {
        for (index, tab) in project.tabs.into_iter().enumerate() {
            let ordinal = index + 1;
            remembered_tabs.push(RememberedTab {
                project_id: project.id.0,
                project: project.name.clone(),
                tab: ordinal,
                tab_name: tab.name.unwrap_or_else(|| format!("Tab {ordinal}")),
                pane_slots: tab.layout.pane_count().unwrap_or(0),
            });
        }
    }
    Ok(Inventory {
        workspace: name.into(),
        source: "catalog",
        structural_sequence: None,
        project_count,
        tab_count: remembered_tabs.len(),
        panes: vec![],
        remembered_tabs,
        warnings,
    })
}

/// One descriptor pins operator requests to the same serving process.
pub(super) struct ControlSession<'a> {
    workspace: &'a str,
    reader: io::BufReader<UnixStream>,
    next_id: u64,
}

impl<'a> ControlSession<'a> {
    pub(super) fn open(socket: &Path, workspace: &'a str) -> io::Result<Self> {
        let endpoint = socket.with_extension("control.sock");
        let stream = bounded_probe(move || UnixStream::connect(endpoint))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        Ok(Self {
            workspace,
            reader: io::BufReader::new(stream),
            next_id: 1,
        })
    }

    pub(super) fn exchange(
        &mut self,
        command: ControlCommand,
    ) -> io::Result<uniterm_proto::ControlResponse> {
        let id = self.next_id;
        self.next_id += 1;
        uniterm_client::control_exchange(
            &mut self.reader,
            &uniterm_proto::ControlRequest {
                version: uniterm_proto::CONTROL_API_VERSION,
                id,
                workspace: self.workspace.into(),
                command,
            },
        )
    }

    fn peer_pid(&self) -> Option<i32> {
        use std::os::fd::AsRawFd as _;
        let fd = self.reader.get_ref().as_raw_fd();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let mut peer = std::mem::MaybeUninit::<libc::ucred>::uninit();
            let mut n = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
            // SAFETY: getsockopt fills the requested ucred; a short result is discarded.
            let rc = unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    peer.as_mut_ptr().cast(),
                    &mut n,
                )
            };
            if rc == 0 && n as usize == std::mem::size_of::<libc::ucred>() {
                // SAFETY: the kernel returned the entire structure above.
                Some(unsafe { peer.assume_init() }.pid)
            } else {
                None
            }
        }
        #[cfg(target_os = "macos")]
        {
            let mut pid: libc::pid_t = 0;
            let mut n = std::mem::size_of_val(&pid) as libc::socklen_t;
            // SAFETY: LOCAL_PEERPID writes one pid into the sized output.
            let rc = unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_LOCAL,
                    libc::LOCAL_PEERPID,
                    (&mut pid as *mut libc::pid_t).cast(),
                    &mut n,
                )
            };
            (rc == 0 && n as usize == std::mem::size_of_val(&pid) && pid > 1).then_some(pid)
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
        {
            let _ = fd;
            None
        }
    }

    fn capabilities(&mut self) -> io::Result<Vec<String>> {
        match self.exchange(ControlCommand::Capabilities)?.result {
            Some(ControlResult::Capabilities { capabilities, .. }) => Ok(capabilities),
            _ => Err(io::Error::other(
                "server did not acknowledge its control capabilities",
            )),
        }
    }

    fn panes(&mut self) -> io::Result<Vec<PaneInfo>> {
        let reply = self.exchange(ControlCommand::PaneList)?;
        if let Some(error) = reply.error {
            return Err(io::Error::other(format!(
                "{}: {}",
                error.code, error.message
            )));
        }
        match reply.result {
            Some(ControlResult::Panes { workspace, panes }) if workspace == self.workspace => {
                Ok(panes)
            }
            _ => Err(io::Error::other(
                "server did not return live Panes for the requested Workspace",
            )),
        }
    }
}

fn live(socket: &Path, name: &str) -> io::Result<(Vec<Row>, Vec<String>)> {
    let mut warnings = Vec::new();
    let mut agents = HashMap::new();
    let inventory = ControlSession::open(socket, name).and_then(|mut session| {
        let panes = session.panes()?;
        if let Some(ControlResult::Fleet { entries, .. }) = session
            .exchange(ControlCommand::AgentList)
            .ok()
            .and_then(|reply| reply.result)
        {
            for entry in entries {
                agents.insert(
                    entry.pane_id,
                    (entry.agent, entry.status.label().to_owned()),
                );
            }
        } else {
            warnings.push("Live agent status unavailable from the control socket".into());
        }
        Ok(panes)
    });
    let panes = match inventory {
        Ok(panes) => panes,
        Err(control_error) => {
            let path = socket.to_owned();
            let (owner, panes) = bounded_probe(move || uniterm_client::pane_list(&path)).map_err(
                |attach_error| {
                    io::Error::other(format!("control: {control_error}; attach: {attach_error}"))
                },
            )?;
            if owner != name {
                return Err(io::Error::other(
                    "attach inventory belongs to a different Workspace",
                ));
            }
            warnings.push(format!("Live agent status unavailable ({control_error})"));
            panes
        }
    };
    let rows = panes
        .into_iter()
        .map(|pane: PaneInfo| {
            let (agent, status) = agents.remove(&pane.id).unzip();
            Row {
                process: None,
                pane_id: pane.id,
                project_id: Some(pane.project.0),
                project: pane.project_name,
                tab: Some(pane.tab),
                tab_name: pane.tab_name,
                focused: Some(pane.active),
                agent,
                status,
                last_recorded_activity: None,
                last_terminal_input: None,
            }
        })
        .collect();
    Ok((rows, warnings))
}

// A saturated Unix listen backlog can block connect() before the first socket
// read timeout starts. Bound the entire read-only probe in this one-shot CLI.
fn bounded_probe<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("doctor-probe".into())
        .spawn(move || {
            let _ = send.send(work());
        })?;
    receive
        .recv_timeout(std::time::Duration::from_secs(7))
        .map_err(io::Error::other)?
}

fn saved(snapshot: persist::Snapshot<()>) -> Vec<Row> {
    let projects: HashMap<_, _> = snapshot
        .projects
        .iter()
        .map(|p| (p.id, p.name.as_str()))
        .collect();
    let mut ordinals = HashMap::new();
    let mut rows = Vec::new();
    for window in snapshot.windows {
        let tab = ordinals.entry(window.project).or_insert(0u32);
        *tab += 1;
        let label = window.name.unwrap_or_else(|| format!("Tab {tab}"));
        for pane in window.panes {
            rows.push(Row {
                process: None,
                pane_id: pane.id,
                project_id: Some(window.project.0),
                project: projects.get(&window.project).copied().unwrap_or("").into(),
                tab: Some(*tab),
                tab_name: label.clone(),
                focused: None,
                agent: pane.agent_launch.map(|a| a.provider),
                status: None,
                last_recorded_activity: None,
                last_terminal_input: None,
            });
        }
    }
    if let Some(pane) = snapshot.overwatch_pane {
        rows.push(Row {
            process: None,
            pane_id: pane.id,
            project_id: None,
            project: String::new(),
            tab: None,
            tab_name: "Overwatch".into(),
            focused: None,
            agent: pane.agent_launch.map(|a| a.provider),
            status: None,
            last_recorded_activity: None,
            last_terminal_input: None,
        });
    }
    rows
}

fn projected_inventory(socket: &Path, name: &str, offline: bool) -> io::Result<Inventory> {
    let live = if offline {
        Err(io::Error::other("offline inventory requested"))
    } else {
        live(socket, name)
    };
    let (source, structural_sequence, mut panes, mut warnings) = match live {
        Ok((panes, warnings)) => ("live", None, panes, warnings),
        Err(live_error) => {
            uniterm_server::privacy::verify(name)?;
            let mut warnings = vec![format!("Live inventory unavailable ({live_error}). Saved Pane IDs and agent bindings are historical.")];
            let checkpoint = match persist::inventory_checkpoint(name) {
                Ok(Some(checkpoint)) => Some(checkpoint),
                Ok(None) if !persist::snapshot_path(name).try_exists()? => None,
                result => {
                    warnings.push(format!(
                        "Checkpoint unavailable ({})",
                        result.err().map_or_else(
                            || "unsupported or invalid snapshot".into(),
                            |e| e.to_string()
                        )
                    ));
                    None
                }
            };
            let checkpoint_sequence = checkpoint.as_ref().map(|snap| snap.event_sequence);
            let recovered = eventlog::recover_snapshot_content(name, checkpoint.clone());
            let snap = match recovered {
                Ok(Some(snap)) => snap,
                Ok(None) => return catalog(name, warnings),
                Err(error) => {
                    warnings.push(format!("Journal replay failed ({error})."));
                    match checkpoint {
                        Some(snapshot) => snapshot,
                        None => return catalog(name, warnings),
                    }
                }
            };
            let seq = snap.event_sequence;
            let source = if checkpoint_sequence == Some(seq) {
                "checkpoint"
            } else {
                "journal"
            };
            (source, Some(seq), saved(snap), warnings)
        }
    };
    let mut by_id: HashMap<_, _> = panes.iter_mut().map(|row| (row.pane_id, row)).collect();
    let mut latest_start = 0;
    let history = uniterm_server::privacy::verify(name).and_then(|()| {
        eventlog::visit_inventory_history(name, |record| {
            use eventlog::LogEvent::*;
            let status = match &record.event {
                AgentStatus { status, .. } => Some(status.label()),
                _ => None,
            };
            let (pane, event) = match record.event {
                TimelineBoundary { .. } => {
                    latest_start = record.sequence;
                    return Ok(());
                }
                PaneClosed { pane } => {
                    if let Some(row) = by_id.get_mut(&PaneId(pane)) {
                        row.last_recorded_activity = None;
                        row.last_terminal_input = None;
                    }
                    return Ok(());
                }
                PaneMetadataSet {
                    pane,
                    observation: Some(eventlog::PaneObservation::TerminalInput { unix_minute }),
                    ..
                } => {
                    let minute_start = unix_minute.checked_mul(60_000).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "invalid terminal input minute")
                    })?;
                    if let Some(row) = by_id.get_mut(&PaneId(pane)) {
                        row.last_terminal_input = Some(TerminalInput {
                            minute_start_unix_ms: minute_start,
                            sequence: record.sequence,
                            before_latest_start: false,
                        });
                    }
                    (pane, "terminal_input")
                }
                PaneSpawned { pane } => {
                    if let Some(row) = by_id.get_mut(&PaneId(pane)) {
                        row.last_terminal_input = None;
                    }
                    (pane, "pane_spawned")
                }
                AgentBound { pane, .. } => (pane, "agent_bound"),
                AgentResumed { pane, .. } => (pane, "agent_resumed"),
                AgentStatus { pane, .. } => (pane, "agent_status"),
                AgentUnbound { pane } => (pane, "agent_unbound"),
                AgentDetail { pane, .. } => (pane, "agent_detail"),
                AgentSessionObserved { pane, .. } => (pane, "agent_session_observed"),
                AgentSessionLinked { pane, .. } => (pane, "agent_session_linked"),
                TimelinePrompt {
                    context: uniterm_core::timeline::TimelineContext { pane: Some(id), .. },
                    ..
                } => (id.0, "retained_prompt"),
                _ => return Ok(()),
            };
            if let Some(row) = by_id.get_mut(&PaneId(pane)) {
                row.last_recorded_activity = Some(Activity {
                    sequence: record.sequence,
                    timestamp_ms: (record.timestamp_ms != 0).then_some(record.timestamp_ms),
                    event,
                    status,
                    before_latest_start: false,
                });
            }
            Ok(())
        })
    });
    if matches!(history, Ok(true)) {
        warnings.push(
            "Activity history ends with an incomplete record. Times reflect its verified prefix."
                .into(),
        );
    }
    if let Err(error) = history {
        for row in by_id.into_values() {
            row.last_recorded_activity = None;
            row.last_terminal_input = None;
        }
        warnings.push(format!("Could not verify activity history ({error})"));
    } else {
        for row in by_id.into_values() {
            if let Some(entry) = row.last_recorded_activity.as_mut() {
                entry.before_latest_start = entry.sequence < latest_start;
            }
            if let Some(input) = row.last_terminal_input.as_mut() {
                input.before_latest_start = input.sequence < latest_start;
            }
        }
    }
    let projects: HashSet<_> = panes.iter().filter_map(|row| row.project_id).collect();
    let tabs: HashSet<_> = panes
        .iter()
        .filter_map(|row| row.project_id.zip(row.tab))
        .collect();
    Ok(Inventory {
        project_count: projects.len(),
        tab_count: tabs.len(),
        workspace: name.into(),
        source,
        structural_sequence,
        remembered_tabs: Vec::new(),
        panes,
        warnings,
    })
}

fn inventory(socket: &Path, name: &str, offline: bool) -> io::Result<Inventory> {
    let projected = projected_inventory(socket, name, offline);
    if projected
        .as_ref()
        .is_ok_and(|report| report.source == "live")
    {
        return projected;
    }
    // Authentication and lock ownership are checked before reading process identity.
    uniterm_server::privacy::verify(name)?;
    let owner = match super::doctor::owner_pid(name) {
        Ok(Some(owner)) => owner,
        Ok(None) => return projected,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return projected,
        Err(e) => {
            return projected.map(|mut report| {
                report
                    .warnings
                    .push(format!("Could not verify the Workspace lock owner ({e})"));
                report
            })
        }
    };
    let mut observed = match uniterm_server::process_watch::inventory::direct_panes(owner, socket) {
        Ok(rows) if super::doctor::owner_pid(name).ok().flatten() == Some(owner) => rows,
        _ => {
            return projected.map(|mut report| {
                report
                    .warnings
                    .push("Could not verify live Pane processes for the Workspace owner".into());
                report
            })
        }
    };
    let mut report = match projected {
        Ok(report) => report,
        Err(e) if !observed.is_empty() => Inventory {
            workspace: name.into(),
            source: "kernel",
            structural_sequence: None,
            project_count: 0,
            tab_count: 0,
            panes: Vec::new(),
            remembered_tabs: Vec::new(),
            warnings: vec![e.to_string()],
        },
        Err(e) => return Err(e),
    };
    for row in &mut report.panes {
        row.process = observed.remove(&row.pane_id);
    }
    for (pane_id, process) in observed {
        report.panes.push(Row {
            pane_id,
            process: Some(process),
            project_id: None,
            project: String::new(),
            tab: None,
            tab_name: String::new(),
            focused: None,
            agent: None,
            status: None,
            last_recorded_activity: None,
            last_terminal_input: None,
        });
    }
    report.warnings.push("Kernel observations identify direct PTY session leaders at the recorded time. Panes without a process observation have unknown liveness.".into());
    Ok(report)
}

pub(super) fn run(args: &[String]) -> i32 {
    let (socket, rest) = match super::project_socket(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("uniterm doctor inventory: {error:?}");
            return 2;
        }
    };
    let json = rest.iter().any(|v| v == "--json");
    let offline = rest.iter().any(|v| v == "--offline");
    let oldest = rest.iter().any(|v| v == "--oldest");
    if rest
        .iter()
        .any(|v| !matches!(v.as_str(), "--json" | "--oldest" | "--offline"))
    {
        eprintln!("usage: ut doctor inventory [-w NAME] [--offline] [--oldest] [--json]");
        return 2;
    }
    let Some(name) = socket
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| uniterm_proto::validate_workspace_name(s).is_ok())
    else {
        eprintln!("uniterm doctor inventory: invalid Workspace socket");
        return 2;
    };
    let result = inventory(&socket, name, offline).map(|mut report| {
        if oldest {
            report.panes.sort_by_key(|row| {
                let time = row
                    .last_recorded_activity
                    .as_ref()
                    .and_then(|event| event.timestamp_ms);
                let sequence = row
                    .last_recorded_activity
                    .as_ref()
                    .map(|event| event.sequence);
                (time.is_none(), time, sequence, row.pane_id.0)
            });
        }
        report
    });
    match result {
        Ok(report) if json => println!(
            "{}",
            serde_json::to_string(&report).expect("inventory serializes")
        ),
        Ok(report) => {
            println!(
                "Workspace {:?} ({}), {} Projects, {} Tabs, {} Panes",
                report.workspace,
                report.source,
                report.project_count,
                report.tab_count,
                report.panes.len()
            );
            for note in report.warnings {
                println!("Warning: {note:?}");
            }
            for tab in report.remembered_tabs {
                println!(
                    "Project {:?} | Tab {} {:?} | {} anonymous Pane slots",
                    tab.project, tab.tab, tab.tab_name, tab.pane_slots
                );
            }
            for row in report.panes {
                let activity = row.last_recorded_activity.map_or_else(
                    || "unknown".into(),
                    |a| {
                        let label = a
                            .status
                            .map_or_else(|| a.event.to_owned(), |s| format!("{} {s}", a.event));
                        let label = if a.before_latest_start {
                            format!("{label} before the latest Workspace start")
                        } else {
                            label
                        };
                        match a.timestamp_ms {
                            Some(ms) => format!("{label} at Unix ms {ms} (event {})", a.sequence),
                            None => format!("{label} (event {}, timestamp unknown)", a.sequence),
                        }
                    },
                );
                let input = row.last_terminal_input.map_or_else(
                    || "unknown".into(),
                    |input| {
                        let previous = if input.before_latest_start {
                            " before the latest Workspace start"
                        } else {
                            ""
                        };
                        format!(
                            "minute starting at Unix ms {}{previous}",
                            input.minute_start_unix_ms
                        )
                    },
                );
                let process = row.process.map_or_else(String::new, |entry| {
                    let fg = entry.foreground_pgid.map_or_else(|| "unknown".into(), |id| id.to_string());
                    format!(" | kernel PTY session PID {} | foreground group {fg} | observed Unix ms {}", entry.session_leader_pid, entry.observed_at_ms)
                });
                let location = match row.tab {
                    Some(tab) => {
                        format!("Project {:?} | Tab {tab} {:?}", row.project, row.tab_name)
                    }
                    None if !row.tab_name.is_empty() => format!("{:?}", row.tab_name),
                    None => "Project and Tab unknown".into(),
                };
                let focus = if row.focused == Some(true) {
                    " (focused)"
                } else {
                    ""
                };
                println!("Pane {}{focus} | {location} | agent {:?} | status {} | last recorded activity {activity} | last terminal input {input}{process}", row.pane_id.0, row.agent.as_deref().unwrap_or("unknown"), row.status.as_deref().unwrap_or("unknown"));
            }
        }
        Err(error) => {
            eprintln!("uniterm doctor inventory: {:?}", error.to_string());
            return 1;
        }
    }
    0
}

#[derive(Serialize)]
struct CloseReport {
    workspace: String,
    closed: Vec<PaneId>,
    unknown: Option<PaneId>,
    remaining: Vec<PaneId>,
    error: Option<String>,
}

/// A legacy server opens files while recording a close. Verify capacity with
/// simultaneous accepted, acknowledged peers before submitting any mutation.
fn legacy_close_capacity(name: &str, socket: &Path, owner: i32) -> io::Result<()> {
    const REQUIRED_SPARE: usize = 8;
    let unavailable = |cause: &str| {
        io::Error::other(format!("legacy close requires {REQUIRED_SPARE} spare descriptors: {cause}. Detach surplus attached clients or exit a selected shell in an already attached terminal, then retry"))
    };
    if super::doctor::owner_pid(name).ok().flatten() != Some(owner) {
        return Err(unavailable("Workspace owner changed"));
    }
    let baseline = super::doctor::open_files(owner)
        .ok_or_else(|| unavailable("cannot count owner descriptors"))?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let limits = std::fs::read_to_string(format!("/proc/{owner}/limits"))?;
        let soft = limits
            .lines()
            .find_map(|line| line.strip_prefix("Max open files"))
            .and_then(|tail| tail.split_whitespace().next())
            .and_then(|value| {
                if value == "unlimited" {
                    Some(usize::MAX)
                } else {
                    value.parse().ok()
                }
            })
            .ok_or_else(|| unavailable("cannot verify the owner soft limit"))?;
        if soft.saturating_sub(baseline) < REQUIRED_SPARE {
            return Err(unavailable("insufficient kernel-reported headroom"));
        }
        let _ = socket;
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let mut probes = Vec::with_capacity(REQUIRED_SPARE);
        for _ in 0..REQUIRED_SPARE {
            let mut probe =
                ControlSession::open(socket, name).map_err(|e| unavailable(&e.to_string()))?;
            probe
                .capabilities()
                .map_err(|e| unavailable(&e.to_string()))?;
            probes.push(probe);
        }
        drop(probes);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if super::doctor::open_files(owner).is_some_and(|count| count <= baseline) {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(unavailable(
                    "the server has not released the probe connections",
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    if super::doctor::owner_pid(name).ok().flatten() != Some(owner) {
        return Err(unavailable("Workspace owner changed"));
    }
    Ok(())
}

fn close_selected(
    socket: &Path,
    name: &str,
    selected: &[PaneId],
    confirmed: bool,
    allow_legacy: bool,
    report: &mut CloseReport,
) -> io::Result<()> {
    let mut session = ControlSession::open(socket, name)?;
    let capabilities = session.capabilities()?;
    let guarded = capabilities
        .iter()
        .any(|cap| cap == "workspace.doctor_close");
    if !guarded && !allow_legacy {
        return Err(io::Error::other("This engine cannot protect the final Pane during concurrent exits. Update it first or explicitly accept this risk with --allow-legacy-close"));
    }
    let legacy_owner = if guarded || capabilities.iter().any(|cap| cap == "workspace.doctor") {
        None
    } else {
        Some(super::doctor::owner_pid(name).ok().flatten().ok_or_else(|| io::Error::other("cannot verify the legacy Workspace owner or its spare descriptors; detach surplus clients before retrying"))?)
    };
    if legacy_owner.is_some() && session.peer_pid() != legacy_owner {
        return Err(io::Error::other(
            "legacy control peer differs from the durable Workspace owner",
        ));
    }
    for (index, pane) in selected.iter().enumerate() {
        let panes = session.panes()?;
        let present: HashSet<_> = panes.iter().map(|p| p.id).collect();
        if let Some(missing) = selected[index..].iter().find(|id| !present.contains(id)) {
            return Err(io::Error::other(format!(
                "Pane {} is absent from the live inventory",
                missing.0
            )));
        }
        if selected.len() - index >= present.len() {
            return Err(io::Error::other(
                "selection would close the final Workspace Pane",
            ));
        }
        if let Some(owner) = legacy_owner {
            legacy_close_capacity(name, socket, owner)?;
        }
        report.unknown = Some(*pane);
        let reply = session.exchange(if guarded {
            ControlCommand::DoctorClose {
                pane: *pane,
                confirmed,
            }
        } else {
            ControlCommand::PaneClose { pane: *pane }
        })?;
        if let Some(error) = reply.error {
            // An oversized response or a failed response path can follow an
            // applied mutation. Only explicit admission refusals prove a no-op.
            if matches!(
                error.code.as_str(),
                "server_busy"
                    | "invalid_request"
                    | "read_only"
                    | "workspace_mismatch"
                    | "final_pane"
                    | "confirmation_required"
            ) {
                report.unknown = None;
            }
            return Err(io::Error::other(format!(
                "{}: {}",
                error.code, error.message
            )));
        }
        match reply.result {
            Some(ControlResult::Mutation {
                resource,
                id: Some(target),
                found,
                accepted,
            }) if resource == "pane" && target == pane.0 => {
                report.unknown = None;
                if !found || !accepted {
                    return Err(io::Error::other(format!(
                        "server declined to close Pane {}",
                        pane.0
                    )));
                }
                report.closed.push(*pane);
            }
            _ => {
                return Err(io::Error::other(
                    "unexpected close acknowledgment; inspect live inventory",
                ))
            }
        }
    }
    Ok(())
}

pub(super) fn close(args: &[String]) -> i32 {
    let (socket, rest) = match super::project_socket(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("uniterm doctor close: {error:?}");
            return 2;
        }
    };
    let mut selected = Vec::new();
    let mut seen = HashSet::new();
    let mut confirm = false;
    let mut allow_legacy = false;
    let mut json = false;
    for arg in &rest {
        match arg.as_str() {
            "--confirm" => confirm = true,
            "--allow-legacy-close" => allow_legacy = true,
            "--json" => json = true,
            value => {
                let Ok(id) = value.parse::<u64>() else {
                    eprintln!("usage: ut doctor close PANE... -w NAME --confirm [--allow-legacy-close] [--json]");
                    return 2;
                };
                if id == 0 || !seen.insert(id) {
                    eprintln!("uniterm doctor close requires distinct positive Pane IDs");
                    return 2;
                }
                selected.push(PaneId(id));
            }
        }
    }
    let Some(name) = socket
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| uniterm_proto::validate_workspace_name(s).is_ok())
    else {
        eprintln!("uniterm doctor close: invalid Workspace socket");
        return 2;
    };
    if !confirm
        || selected.is_empty()
        || args
            .iter()
            .filter(|arg| matches!(arg.as_str(), "-w" | "--workspace"))
            .count()
            != 1
    {
        eprintln!(
            "usage: ut doctor close PANE... -w NAME --confirm [--allow-legacy-close] [--json]"
        );
        return 2;
    }
    let mut report = CloseReport {
        workspace: name.into(),
        closed: Vec::new(),
        unknown: None,
        remaining: Vec::new(),
        error: None,
    };
    report.error = close_selected(&socket, name, &selected, confirm, allow_legacy, &mut report)
        .err()
        .map(|e| e.to_string());
    let unresolved = report.closed.len() + usize::from(report.unknown.is_some());
    report.remaining = selected[unresolved..].to_vec();
    if json {
        println!(
            "{}",
            serde_json::to_string(&report).expect("close report serializes")
        );
    } else {
        for pane in &report.closed {
            println!("Closed Pane {}", pane.0);
        }
        if let Some(pane) = report.unknown {
            eprintln!(
                "Unknown outcome for Pane {}. Inspect live inventory before retrying.",
                pane.0
            );
        }
        if let Some(error) = &report.error {
            eprintln!(
                "uniterm doctor close: {error:?}; remaining IDs {:?}",
                report.remaining.iter().map(|id| id.0).collect::<Vec<_>>()
            );
        }
    }
    i32::from(report.error.is_some())
}
