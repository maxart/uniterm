//! On-demand host diagnostics and verified activation for one local Workspace.

use serde::Serialize;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use uniterm_proto::{ControlCommand, ControlResult};

const USAGE: &str = "ut doctor [repair|inventory|close] [-w NAME] [--json]\n  repair [--version RELEASE]\n  inventory [--offline] [--oldest]\n  close PANE... -w NAME --confirm [--allow-legacy-close]";

#[derive(Serialize)]
struct Report {
    workspace: String,
    cli: &'static str,
    target_release: Option<String>,
    serving_before: Option<String>,
    serving: Option<String>,
    owner_pid: Option<i32>,
    open_files: Option<usize>,
    soft_limit: Option<u64>,
    hard_limit: Option<u64>,
    pending_panes: Option<usize>,
    storage_repair_pending: Option<bool>,
    durability_error: Option<String>,
    activation: Option<crate::update::live_server::Report>,
    error: Option<String>,
}

pub(super) fn owner_pid(name: &str) -> io::Result<Option<i32>> {
    let claim = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(uniterm_server::persist::lock_path(name))?;
    if !claim.metadata()?.is_file() {
        return Err(io::Error::other("invalid Workspace claim"));
    }
    let mut query = libc::flock {
        l_type: libc::F_WRLCK as _,
        l_whence: libc::SEEK_SET as _,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    // SAFETY: a nonblocking query of a regular file. It does not acquire a lock.
    if unsafe { libc::fcntl(claim.as_raw_fd(), libc::F_GETLK, &mut query) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((query.l_type == libc::F_WRLCK as libc::c_short && query.l_pid > 1).then_some(query.l_pid))
}

#[cfg(target_os = "macos")]
pub(super) fn open_files(pid: i32) -> Option<usize> {
    let record = std::mem::size_of::<libc::proc_fdinfo>();
    // The null query estimates table capacity. Count the records actually
    // returned and grow once if the process allocated more descriptors.
    let query = |buffer, length| unsafe {
        libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, buffer, length)
    };
    let mut bytes = usize::try_from(query(std::ptr::null_mut(), 0)).ok()?;
    for _ in 0..2 {
        bytes = bytes.checked_add(16 * record)?;
        if bytes > 16 * 1024 * 1024 {
            return None;
        }
        let mut buffer = vec![0u64; bytes.div_ceil(8)];
        let size = (buffer.len() * 8) as i32;
        // proc_pidinfo writes within the supplied aligned allocation.
        let count = query(buffer.as_mut_ptr().cast(), size);
        if count <= 0 {
            return None;
        }
        if count < size {
            return Some(count as usize / record);
        }
        bytes = bytes.checked_mul(2)?;
    }
    None
}

#[cfg(not(target_os = "macos"))]
pub(super) fn open_files(pid: i32) -> Option<usize> {
    std::fs::read_dir(format!("/proc/{pid}/fd"))
        .ok()?
        .try_fold(0, |n, entry| entry.ok().map(|_| n + 1))
}

fn inspect(socket: &Path, report: &mut Report, repair: bool) -> io::Result<()> {
    let name = report.workspace.clone();
    let mut session = super::doctor_inventory::ControlSession::open(socket, &name)?;
    let reply = session.exchange(ControlCommand::Capabilities)?;
    let Some(ControlResult::Capabilities {
        server_build,
        capabilities,
        ..
    }) = reply.result
    else {
        return Err(io::Error::other(reply.error.map_or_else(
            || "missing Workspace capabilities".into(),
            |e| e.message,
        )));
    };
    report.serving = server_build.map(|build| build.version);
    if capabilities.iter().any(|c| c == "workspace.doctor") {
        let reply = session.exchange(ControlCommand::Doctor { repair })?;
        let Some(ControlResult::Doctor {
            soft_limit,
            hard_limit,
            pending_panes,
            storage_repair_pending,
            durability_error,
        }) = reply.result
        else {
            return Err(io::Error::other(
                reply
                    .error
                    .map_or_else(|| "missing doctor response".into(), |e| e.message),
            ));
        };
        report.soft_limit = Some(soft_limit);
        report.hard_limit = Some(hard_limit);
        report.pending_panes = Some(pending_panes);
        report.storage_repair_pending = Some(storage_repair_pending);
        report.durability_error = durability_error;
    } else {
        report.soft_limit = None;
        report.hard_limit = None;
        report.pending_panes = None;
        report.storage_repair_pending = None;
        report.durability_error = None;
    }
    Ok(())
}

fn diagnose(socket: &Path, report: &mut Report, repair: bool) -> io::Result<()> {
    inspect(socket, report, repair)?;
    report.serving_before.clone_from(&report.serving);
    // The storage worker owns the final result. Start activation only after it
    // acknowledges repair, including writes already in flight when doctor ran.
    if repair {
        for delay in [75, 200, 500, 1000, 2000, 4000, 6000] {
            if report.storage_repair_pending != Some(true) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(delay));
            inspect(socket, report, false)?;
        }
        if report.storage_repair_pending == Some(true) {
            return Ok(());
        }
    }
    let target = report
        .target_release
        .clone()
        .unwrap_or_else(|| report.cli.into());
    if repair && report.serving.as_deref() != Some(target.as_str()) {
        if report.target_release.is_none() && report.cli != env!("CARGO_PKG_VERSION") {
            return Err(io::Error::other(
                "run doctor repair --version X.Y.Z with the release already installed beside the serving engine",
            ));
        }
        let release = format!("v{target}");
        let activation = crate::update::live_server::repair_workspace(socket, &release)?;
        if activation.error.is_none() {
            report.serving.clone_from(&activation.version);
        }
        report.error = activation.error.clone();
        report.activation = Some(activation);
        if report.error.is_none() {
            inspect(socket, report, false)?;
            if report.serving.as_deref() != Some(target.as_str()) {
                return Err(io::Error::other(format!(
                    "Workspace did not report the requested release {release} after activation"
                )));
            }
        }
    }
    // Observe the result of repair work scheduled on the serving engine.
    if repair && report.error.is_none() {
        for delay in [75, 200, 500, 1000] {
            if report.pending_panes.unwrap_or(0) == 0 && report.durability_error.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(delay));
            inspect(socket, report, false)?;
        }
    }
    Ok(())
}

pub(super) fn command(args: &[String]) -> i32 {
    if args.iter().any(|s| s == "--help") || args == ["help"] {
        println!("{USAGE}");
        return 0;
    }
    let restricted = std::env::var_os("UNITERM_SOCKET").is_some_and(|path| {
        matches!(
            Path::new(&path)
                .parent()
                .and_then(Path::file_name)
                .and_then(|v| v.to_str()),
            Some("manager" | "inbox")
        )
    }) || std::env::var_os("UNITERM_INBOX_IDENTITY")
        .is_some_and(|id| !id.is_empty());
    if restricted {
        eprintln!("uniterm doctor requires an unrestricted operator endpoint");
        return 1;
    }
    match args.first().map(String::as_str) {
        Some("inventory") => return crate::doctor_inventory::run(&args[1..]),
        Some("close") => return crate::doctor_inventory::close(&args[1..]),
        _ => {}
    }
    let Ok((socket, rest)) = super::project_socket(args) else {
        eprintln!("{USAGE}");
        return 2;
    };
    let Some(name) = socket
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| uniterm_proto::validate_workspace_name(s).is_ok())
    else {
        eprintln!("uniterm doctor: invalid Workspace name");
        return 2;
    };
    let mut repair = false;
    let mut json = false;
    let mut target_release = None;
    let mut options = rest.iter();
    while let Some(option) = options.next() {
        match option.as_str() {
            "repair" | "--repair" if !repair => repair = true,
            "--json" => json = true,
            "--version" if target_release.is_none() => {
                let Some((major, minor, patch)) =
                    options.next().and_then(|v| super::update::version(v))
                else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                target_release = Some(format!("{major}.{minor}.{patch}"));
            }
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        }
    }
    if target_release.is_some() && !repair {
        eprintln!("{USAGE}");
        return 2;
    }
    let pid = owner_pid(name).ok().flatten();
    let mut report = Report {
        workspace: name.into(),
        cli: uniterm_proto::BUILD_VERSION,
        target_release,
        serving_before: None,
        serving: None,
        owner_pid: pid,
        open_files: pid.and_then(open_files),
        soft_limit: None,
        hard_limit: None,
        pending_panes: None,
        storage_repair_pending: None,
        durability_error: None,
        activation: None,
        error: None,
    };
    if let Err(error) = diagnose(&socket, &mut report, repair) {
        report.error = Some(format!("{error}. Inspect saved state with ut doctor inventory -w {name} --offline --oldest. If an old server cannot accept connections, use an already attached terminal to exit a chosen shell or detach surplus clients, then retry."));
    }
    if json {
        println!(
            "{}",
            serde_json::to_string(&report).expect("doctor report serializes")
        );
    } else {
        println!(
            "Workspace {}  |  doctor CLI {}  |  serving {}",
            super::terminal_safe(name),
            report.cli,
            report
                .serving
                .as_deref()
                .map(super::terminal_safe)
                .unwrap_or_else(|| "unknown".into())
        );
        if let Some(pid) = pid {
            println!("Durable lock owner PID {pid}");
        }
        if let Some(open) = report.open_files {
            println!("Open descriptors before diagnosis: {open}");
        }
        if let (Some(soft), Some(hard)) = (report.soft_limit, report.hard_limit) {
            println!("Serving descriptor limits: soft {soft}, hard {hard}");
        }
        if let Some(pending) = report.pending_panes {
            println!("Panes waiting for descriptors: {pending}");
        }
        if report.storage_repair_pending == Some(true) {
            eprintln!("Storage repair is still in progress. Run doctor again to check the writer's result.");
        }
        if let Some(message) = &report.durability_error {
            eprintln!("Storage: {}", super::terminal_safe(message));
        }
        if let Some(activation) = &report.activation {
            activation.print();
        }
        if let Some(error) = report.error.as_ref().filter(|error| {
            report.activation.as_ref().and_then(|a| a.error.as_ref()) != Some(*error)
        }) {
            eprintln!("uniterm doctor: {}", super::terminal_safe(error));
        }
    }
    i32::from(
        report.error.is_some()
            || report.storage_repair_pending == Some(true)
            || report.durability_error.is_some()
            || report.pending_panes.is_some_and(|n| n > 0),
    )
}
