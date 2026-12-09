//! Explicit server activation. The installed CLI selects a Workspace, while
//! the serving engine independently selects and verifies the release image.

use super::{
    install_lock, options, platform, release_tag, trusted_directory, verify_installed_pair,
    version, workspace_build, Download, Https, Options, Stage, MAX_METADATA, REPO,
};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use uniterm_core::overwatch::{Operation, State};

struct ServingImage {
    directory: PathBuf,
    identity: Option<(u64, u64)>,
}

static SERVER_INSTALLATION: std::sync::OnceLock<ServingImage> = std::sync::OnceLock::new();

pub(crate) fn enable_server_activation() {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let image = std::path::Path::new("/proc/self/exe");
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let image = exe.as_path();
            let identity = fs::metadata(image).ok().map(|m| (m.dev(), m.ino()));
            let _ = SERVER_INSTALLATION.set(ServingImage {
                directory: dir.to_owned(),
                identity,
            });
            uniterm_server::server::handoff::register_launcher(launch_verified);
        }
    }
}

fn launch_verified(
    workspace: &str,
    release: &str,
    channel: std::os::unix::net::UnixStream,
) -> io::Result<Option<std::process::Child>> {
    use std::os::fd::OwnedFd;
    let (a, b, c) = version(release).ok_or_else(|| io::Error::other("invalid release number"))?;
    if release != format!("v{a}.{b}.{c}") {
        return Err(io::Error::other("expected a canonical release tag"));
    }
    let serving = SERVER_INSTALLATION
        .get()
        .ok_or_else(|| io::Error::other("unknown installation directory"))?;
    let directory = trusted_directory(&serving.directory, false)?;
    let stage = Stage::create(&std::env::temp_dir())?;
    let metadata = stage.0.join("release.json");
    let requested = Options {
        version: Some(release.to_owned()),
        ..Default::default()
    };
    let tag = release_tag(&requested, &metadata, &Https)?;
    if tag != release {
        return Err(io::Error::other("release metadata changed"));
    }
    let sums = stage.0.join("SHA256SUMS");
    Https.fetch(
        &format!("https://github.com/{REPO}/releases/download/{tag}/SHA256SUMS"),
        &sums,
        MAX_METADATA,
    )?;
    let manifest = fs::read_to_string(sums)?;
    let _pin = install_lock(&directory, libc::LOCK_SH)?;
    verify_installed_pair(&directory, &manifest, platform()?)?;
    if release.strip_prefix('v') == Some(uniterm_proto::BUILD_VERSION) {
        for name in ["uniterm", "ut"] {
            let current = fs::metadata(directory.join(name))?;
            if serving.identity == Some((current.dev(), current.ino())) {
                return Ok(None);
            }
        }
    }
    Command::new(directory.join("uniterm"))
        .args(["--internal-live-server", workspace])
        .stdin(Stdio::from(OwnedFd::from(channel)))
        .spawn()
        .map(Some)
}

pub(crate) fn candidate(args: &[String]) -> i32 {
    use std::os::fd::AsFd;
    let result = (|| -> io::Result<()> {
        let [name] = args else {
            return Err(io::Error::other("expected Workspace name"));
        };
        uniterm_server::server::handoff::prepare_handoff_bootstrap()?;
        let path = crate::checked_socket_path(name).map_err(io::Error::other)?;
        let channel =
            std::os::unix::net::UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
        channel.peer_addr()?;
        // Drop the extra socket endpoint before any subprocess can inherit stdin.
        let null = File::open("/dev/null")?;
        // SAFETY: the duplicated channel remains owned, fd zero is reserved for stdin.
        if unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) } < 0 {
            return Err(io::Error::last_os_error());
        }
        enable_server_activation();
        uniterm_server::server::handoff::run_candidate(
            &path,
            name,
            channel,
            &format!("v{}", uniterm_proto::BUILD_VERSION),
        )
    })();
    if let Err(error) = result {
        eprintln!(
            "uniterm: live Workspace bootstrap: {}",
            crate::terminal_safe(&error.to_string())
        );
        return 1;
    }
    0
}

pub(super) fn activate_server(args: &[String]) -> i32 {
    let parsed = crate::project_socket(args).and_then(|(socket, mut rest)| {
        rest.retain(|a| a != "--activate-server");
        let options = options(&rest)?;
        if options.stop_dev_servers {
            return Err("--stop-dev-servers is available with plain ut update".into());
        }
        if options.check {
            return Err("--check cannot be combined with --activate-server".into());
        }
        Ok((socket, options))
    });
    let (socket, options) = match parsed {
        Ok(value) => value,
        Err(error) => {
            eprintln!("uniterm update: {}", crate::terminal_safe(&error));
            return 2;
        }
    };
    let release = options
        .version
        .unwrap_or_else(|| format!("v{}", env!("CARGO_PKG_VERSION")));
    let workspace = socket.file_stem().unwrap_or_default().to_string_lossy();
    let progress = super::Progress::start(
        !options.json,
        &format!(
            "Updating Workspace {} to {release}",
            crate::terminal_safe(&workspace)
        ),
    );
    let report = match workspace_build(&socket) {
        Ok(Some(build)) if compatible(&build) => match socket_identity(&socket) {
            Ok(identity) => transfer(&socket, &release, identity),
            Err(error) => Report::refused(Some(build.version), error.to_string()),
        },
        Ok(build) => Report::refused(build.map(|build| build.version), INCOMPATIBLE),
        Err(error) => Report::refused(None, format!("Could not read the serving build for Workspace {workspace} before activation: {error}")),
    };
    drop(progress);
    let report = Report {
        workspace: workspace.into_owned(),
        ..report
    };
    if options.json {
        println!("{}", serde_json::to_string(&report).unwrap());
    } else {
        report.print();
    }
    i32::from(report.error.is_some())
}

const INCOMPATIBLE: &str = "running Workspace does not support this live update format; it will use the installed release on its next normal start";

fn compatible(build: &uniterm_proto::WorkspaceBuild) -> bool {
    build.wire_protocol == uniterm_proto::WIRE_PROTOCOL_VERSION
        && build.live_handoff == Some(uniterm_server::server::handoff::CHECKPOINT_VERSION)
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Report {
    workspace: String,
    activated: Option<bool>,
    pub(crate) version: Option<String>,
    pub(crate) error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    overwatch_restored: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    stopped_dev_ports: Vec<u16>,
}

impl Report {
    fn refused(version: Option<String>, reason: impl Into<String>) -> Self {
        Self {
            activated: Some(false),
            version,
            error: Some(reason.into()),
            ..Default::default()
        }
    }

    pub(crate) fn print(&self) {
        let name = crate::terminal_safe(&self.workspace);
        if let Some(error) = &self.error {
            let serving = self
                .version
                .as_ref()
                .map(|v| format!(" (serving {})", crate::terminal_safe(v)))
                .unwrap_or_default();
            eprintln!("Workspace {name}{serving}: {}", crate::terminal_safe(error));
        } else if let Some(version) = &self.version {
            let verb = if self.activated == Some(false) {
                "already runs"
            } else {
                "now runs"
            };
            println!("Workspace {name} {verb} {}", crate::terminal_safe(version));
        }
        if !self.stopped_dev_ports.is_empty() {
            println!(
                "Workspace {name} stopped development servers on ports {}",
                self.stopped_dev_ports
                    .iter()
                    .map(u16::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        if self.overwatch_restored == Some(true) {
            println!("Workspace {name}: Overwatch is back on.");
        }
    }
}

fn request_activation(socket: &Path, release: &str) -> Report {
    match uniterm_client::activate_server(socket, release.to_owned()) {
        Ok(report) => Report {
            activated: Some(report.activated),
            error: report.error.or_else(|| (Some(report.version.as_str()) != release.strip_prefix('v'))
                .then(|| format!("expected {release}, but the server reports {}", report.version))),
            version: Some(report.version),
            ..Default::default()
        },
        Err(error) => Report {
            error: Some(format!("Activation outcome unknown ({error}). Check the serving build with ut update --status.")),
            ..Default::default()
        },
    }
}

fn overwatch(socket: &Path, operation: Operation) -> io::Result<State> {
    let response = uniterm_client::control_request(
        socket,
        uniterm_proto::ControlCommand::Overwatch { operation },
    )?;
    match response.result {
        Some(uniterm_proto::ControlResult::Overwatch { state }) => Ok(state),
        _ => Err(io::Error::other(
            response
                .error
                .map_or_else(|| "missing Overwatch state".into(), |e| e.message),
        )),
    }
}

/// Serialize an operator's targeted repair with the installer's Workspace sweep.
pub(crate) fn repair_workspace(socket: &Path, release: &str) -> io::Result<Report> {
    let directory = socket
        .parent()
        .ok_or_else(|| io::Error::other("missing Workspace socket directory"))?;
    let _lock = install_lock(directory, libc::LOCK_EX)?;
    let mut report = activate_running(socket, release, false, false)?;
    report.workspace = socket
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    Ok(report)
}

fn activate_running(
    socket: &Path,
    release: &str,
    allow_downgrade: bool,
    progress: bool,
) -> io::Result<Report> {
    let (build, capabilities) = super::workspace_capabilities(socket)?;
    let Some(build) = build else {
        return Ok(Report::refused(None, INCOMPATIBLE));
    };
    if Some(build.version.as_str()) == release.strip_prefix('v') {
        return Ok(Report {
            activated: Some(false),
            version: Some(build.version),
            ..Default::default()
        });
    }
    if !allow_downgrade
        && version(build.version.split('-').next().unwrap_or_default()) > version(release)
    {
        return Ok(Report::refused(
            Some(build.version),
            format!("server is newer than {release}; use --version to request a downgrade"),
        ));
    }
    if !compatible(&build) {
        return Ok(Report::refused(Some(build.version), INCOMPATIBLE));
    }

    let name = socket.file_stem().unwrap_or_default().to_string_lossy();
    let _progress = super::progress::Progress::start(
        progress,
        &format!(
            "Updating Workspace {} to {release}",
            crate::terminal_safe(&name)
        ),
    );
    let identity = socket_identity(socket)?;
    // These shipped engines refuse *any* tracked listener. Discover that
    // before stopping a healthy Overwatch chat or launching a candidate.
    if !capabilities.iter().any(|c| c == "update.tracked_listeners")
        && matches!(build.version.as_str(), "1.2.31" | "1.2.32" | "1.2.33")
        && uniterm_client::development_servers(socket).is_ok_and(|rows| !rows.is_empty())
    {
        return Ok(Report::refused(
            Some(build.version),
            listeners::TRACKED_BLOCK,
        ));
    }
    let state = overwatch(socket, Operation::Status)?;
    if !state.enabled {
        return Ok(transfer(socket, release, identity));
    }

    // Progress threads inherit blocked termination signals. Defer them here until the
    // desired state is restored, including when a service manager stops it.
    let _signals = RestoreSignals::defer()?;
    if socket_identity(socket)? != identity {
        return Err(io::Error::other("Workspace listener changed"));
    }
    // A lost disable acknowledgement can still mean the assistant stopped.
    let mut report = match overwatch(socket, Operation::Disable) {
        Ok(state) if !state.enabled => transfer(socket, release, identity),
        Ok(_) => Report::refused(Some(build.version), "Overwatch is still enabled"),
        Err(error) => Report::refused(
            Some(build.version),
            format!("could not confirm Overwatch stopped: {error}"),
        ),
    };
    let restore = restore_overwatch(socket, identity);
    report.overwatch_restored = Some(restore.is_ok());
    if let Err(error) = restore {
        let previous = report
            .error
            .take()
            .map(|message| format!("{message}. "))
            .unwrap_or_default();
        let name = socket.file_stem().unwrap_or_default().to_string_lossy();
        report.error = Some(format!("{previous}Could not restore Overwatch ({error}). Check ut overwatch status -w {name} and use ut overwatch on -w {name} to restore it."));
    }
    Ok(report)
}

fn transfer(socket: &Path, release: &str, identity: (u64, u64)) -> Report {
    let mut report = request_activation(socket, release);
    // Older serving engines return these explicit pre-commit deferrals while
    // the PTY retires or runtime replies drain. Never replay an unknown outcome.
    // A saturated engine may use its two-second fallback to retire a Pane
    // after a confirmed close. Give that specific refusal one later retry.
    for delay in [100, 300, 800, 1500] {
        if report.activated != Some(false)
            || !retryable_refusal(report.error.as_deref())
            || (delay == 1500 && report.error.as_deref() != Some("a Pane is closing or recovering"))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(delay));
        if socket_identity(socket).ok() != Some(identity) {
            return Report {
                error: Some("The Workspace listener changed after the update was refused. Check the current owner with ut update --status.".into()),
                ..Default::default()
            };
        }
        report = request_activation(socket, release);
    }
    if report.activated.is_none() && socket_identity(socket).ok() == Some(identity) {
        if let Ok(Some(owner)) = workspace_build(socket) {
            if Some(owner.version.as_str()) == release.strip_prefix('v') {
                report.error = None;
            }
            report.version = Some(owner.version);
        }
    }
    if report.activated == Some(false) {
        match report.error.as_deref() {
            Some("Too many open files (os error 24)") => report.error = Some(
                "The running server kept its terminals. It needs more free file handles for a live update. Use ut doctor inventory --offline --oldest for this Workspace. Free handles through a connected client or use ut doctor close for explicitly selected live Panes, then run ut doctor repair for this Workspace.".into()),
            Some("Message too long (os error 40)") => report.error = Some(
                "The running server kept its terminals. macOS could not transfer the live terminal handles. Detach unused clients and retry when terminal output has settled.".into()),
            _ => {}
        }
    }
    report
}

// Legacy servers return only a string for a definite pre-commit refusal.
fn retryable_refusal(error: Option<&str>) -> bool {
    matches!(
        error,
        Some(
            "a Pane is closing or recovering"
                | "Workspace has pending runtime replies; retry the update"
                | "Workspace has pending work; retry the update"
                | "Workspace has a background operation in progress"
                | "Too many open files (os error 24)"
                | "Message too long (os error 40)"
        )
    )
}

fn restore_overwatch(socket: &Path, identity: (u64, u64)) -> io::Result<()> {
    let mut delays = [100, 300, 800].into_iter();
    loop {
        if socket_identity(socket)? != identity {
            return Err(io::Error::other("Workspace listener changed"));
        }
        match overwatch(socket, Operation::Enable) {
            Ok(state) if state.enabled => return Ok(()),
            Ok(_) => return Err(io::Error::other("Workspace still reports Overwatch off")),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::NotFound
                        | io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::BrokenPipe
                ) =>
            {
                let Some(delay) = delays.next() else {
                    return Err(error);
                };
                std::thread::sleep(Duration::from_millis(delay));
                if socket_identity(socket)? == identity
                    && overwatch(socket, Operation::Status).is_ok_and(|state| state.enabled)
                {
                    return Ok(());
                }
            }
            Err(error) => return Err(error),
        }
    }
}

pub(super) struct RestoreSignals(libc::sigset_t);

impl RestoreSignals {
    pub(super) fn defer() -> io::Result<Self> {
        // SAFETY: sigemptyset initializes set. pthread_sigmask writes the
        // previous thread mask before we construct the guard.
        unsafe {
            let mut set = std::mem::MaybeUninit::uninit();
            libc::sigemptyset(set.as_mut_ptr());
            let mut set = set.assume_init();
            for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                libc::sigaddset(&mut set, signal);
            }
            let mut previous = std::mem::MaybeUninit::uninit();
            let error = libc::pthread_sigmask(libc::SIG_BLOCK, &set, previous.as_mut_ptr());
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error));
            }
            Ok(Self(previous.assume_init()))
        }
    }
}

impl Drop for RestoreSignals {
    fn drop(&mut self) {
        // SAFETY: self.0 is the initialized mask saved on this worker thread.
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, std::ptr::null_mut());
        }
    }
}

fn socket_identity(path: &Path) -> io::Result<(u64, u64)> {
    let metadata = fs::symlink_metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

/// A single sweep owns Overwatch restoration for each stale Workspace.
/// The directory lock serializes independent updaters across installations.
pub(super) fn sweep(
    release: &str,
    allow_downgrade: bool,
    progress: bool,
    approval: super::StopApproval,
) -> io::Result<Vec<Report>> {
    let _lock = match install_lock(&crate::socket_dir(), libc::LOCK_EX) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let sockets = crate::workspace_sockets()?;
    let mut reports = Vec::new();
    let mut blocked = Vec::new();
    for (name, socket) in sockets {
        let identity = socket_identity(&socket);
        let result = match crate::probe_socket(&socket) {
            crate::SocketHealth::Stale => continue,
            crate::SocketHealth::Indeterminate(error) => Err(error),
            crate::SocketHealth::Live { .. } => {
                activate_running(&socket, release, allow_downgrade, progress)
            }
        };
        let mut report = result.unwrap_or_else(|e| Report::refused(None, e.to_string()));
        report.workspace = name;
        if matches!(
            report.error.as_deref(),
            Some(listeners::LEGACY_BLOCK | listeners::TRACKED_BLOCK)
        ) {
            match identity {
                Ok(id) => blocked.push((reports.len(), socket, id)),
                Err(e) => report.error = Some(e.to_string()),
            }
        }
        reports.push(report);
    }
    listeners::resolve(
        blocked,
        &mut reports,
        release,
        allow_downgrade,
        progress,
        approval,
    );
    Ok(reports)
}

#[path = "listeners.rs"]
mod listeners;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use uniterm_proto::{encode_frame, FrameDecoder, ServerActivation, ServerMessage};

    #[test]
    fn legacy_handle_refusals_retry_but_a_lost_commit_reply_does_not() {
        for lose_reply in [false, true] {
            let dir = Stage::create(Path::new("/tmp")).unwrap();
            let path = dir.0.join("update.sock");
            let listener = UnixListener::bind(&path).unwrap();
            let identity = socket_identity(&path).unwrap();
            let peer = std::thread::spawn(move || {
                for error in [
                    Some("Too many open files (os error 24)"),
                    Some("Message too long (os error 40)"),
                    None,
                ] {
                    let (mut client, _) = listener.accept().unwrap();
                    let mut decoder = FrameDecoder::new();
                    let mut bytes = [0; 512];
                    while decoder
                        .decode::<uniterm_proto::ClientMessage>()
                        .unwrap()
                        .is_none()
                    {
                        let n = client.read(&mut bytes).unwrap();
                        assert!(n > 0);
                        decoder.push(&bytes[..n]);
                    }
                    if lose_reply {
                        break;
                    }
                    client
                        .write_all(&encode_frame(&ServerMessage::ServerUpgradeResult(
                            ServerActivation {
                                activated: error.is_none(),
                                version: if error.is_none() { "1.2.35" } else { "1.2.33" }.into(),
                                error: error.map(str::to_owned),
                            },
                        )))
                        .unwrap();
                }
                listener
            });
            let report = transfer(&path, "v1.2.35", identity);
            let listener = peer.join().unwrap();
            if lose_reply {
                assert!(report.activated.is_none());
                assert!(report.error.unwrap().contains("outcome unknown"));
            } else {
                assert_eq!(report.activated, Some(true));
                assert!(report.error.is_none());
            }
            listener.set_nonblocking(true).unwrap();
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
    }
}
