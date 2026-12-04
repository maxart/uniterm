//! On-demand listener termination scoped to the source PTY session.
//! Process and socket inspection happens only for an explicit stop action.

use std::time::{Duration, Instant};

use crate::process_watch::ProcessWatch;

/// Stop the selected port's owners, preserving other jobs and the Pane shell.
pub(crate) fn stop_listener(session: u32, port: u16) -> Result<(), String> {
    stop(session, port).map_err(|error| error.to_string())
}

fn in_session(pid: i32, session: u32) -> bool {
    // SAFETY: getsid only queries the supplied positive process id.
    pid > 1 && session > 1 && unsafe { libc::getsid(pid) } == session as i32
}

fn stop(session: u32, port: u16) -> std::io::Result<()> {
    let plan = ListenerStop::capture(session, port)?;
    if plan.owners.is_empty() {
        return Err(std::io::Error::other(
            "No listener owned by the source pane was found",
        ));
    }
    plan.stop()
}

struct Owner {
    watch: ProcessWatch,
    #[cfg(target_os = "macos")]
    identity: crate::pty::darwin_identity::Target,
}

impl Owner {
    fn capture(pid: i32) -> std::io::Result<Self> {
        let watch = ProcessWatch::new(pid)?;
        #[cfg(target_os = "macos")]
        let identity = crate::pty::darwin_identity::process_identity(pid)?.0;
        if watch.wait_exit(Duration::ZERO)? {
            return Err(std::io::Error::other("listener exited during inspection"));
        }
        Ok(Self {
            watch,
            #[cfg(target_os = "macos")]
            identity,
        })
    }

    fn signal(&self, signal: i32) -> std::io::Result<()> {
        #[cfg(target_os = "macos")]
        {
            self.identity
                .signal(crate::pty::darwin_identity::signal_function()?, signal)
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.watch.signal(signal)
        }
    }
}

/// Pins the process identities behind one Pane listener across an update confirmation.
pub struct ListenerStop {
    session: ProcessWatch,
    port: u16,
    owners: Vec<Owner>,
}

impl ListenerStop {
    fn capture(session: u32, port: u16) -> std::io::Result<Self> {
        let anchor = ProcessWatch::new(i32::try_from(session).map_err(std::io::Error::other)?)?;
        let owners = listener_owners(session, port)?
            .into_iter()
            .map(Owner::capture)
            .collect::<std::io::Result<_>>()?;
        let plan = Self {
            session: anchor,
            port,
            owners,
        };
        plan.validate()?;
        Ok(plan)
    }

    /// Prepare a bulk update while preserving the Pane session leader.
    pub fn for_update(session: u32, port: u16) -> std::io::Result<Self> {
        let plan = Self::capture(session, port)?;
        if plan
            .owners
            .iter()
            .any(|owner| owner.watch.pid == plan.session.pid)
        {
            return Err(std::io::Error::other(
                "the listener is the Pane session leader; stopping it would close the Pane",
            ));
        }
        Ok(plan)
    }

    /// Already-exited listeners need only drain from the serving engine's projection.
    pub fn has_owners(&self) -> bool {
        !self.owners.is_empty()
    }

    /// Identify the processes the user would authorize stopping, without exposing arguments.
    pub fn processes(&self) -> impl Iterator<Item = (i32, Option<std::ffi::OsString>)> + '_ {
        self.owners.iter().map(|owner| {
            let pid = owner.watch.pid;
            let name = crate::process_watch::executable_path(pid)
                .and_then(|path| path.file_name().map(|name| name.to_owned()));
            (pid, name)
        })
    }

    /// Reject a changed listener, including a process which reused the same PID.
    pub fn validate(&self) -> std::io::Result<()> {
        let session = self.session.pid as u32;
        let current = listener_owners(session, self.port)?;
        if self.session.wait_exit(Duration::ZERO)? {
            return Err(std::io::Error::other("the source Pane session ended"));
        }
        if current.is_empty() && super::probe_local_port(self.port) != super::PortProbe::Refused {
            return Err(std::io::Error::other(format!(
                "could not confirm ownership of port {} in the source Pane",
                self.port
            )));
        }
        for &pid in &current {
            let Some(owner) = self.owners.iter().find(|owner| owner.watch.pid == pid) else {
                return Err(std::io::Error::other("the listening process changed"));
            };
            if !in_session(pid, session) || owner.watch.wait_exit(Duration::ZERO)? {
                return Err(std::io::Error::other("the listening process changed"));
            }
        }
        for owner in &self.owners {
            if !owner.watch.wait_exit(Duration::ZERO)? && !current.contains(&owner.watch.pid) {
                return Err(std::io::Error::other(
                    "a process no longer owns the selected listener",
                ));
            }
        }
        Ok(())
    }

    /// Stop the validated owners and wait for the kernel to confirm their exit.
    pub fn stop(&self) -> std::io::Result<()> {
        self.validate()?;
        for owner in &self.owners {
            owner.signal(libc::SIGTERM)?;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        for owner in &self.owners {
            if !owner
                .watch
                .wait_exit(deadline.saturating_duration_since(Instant::now()))?
            {
                owner.signal(libc::SIGKILL)?;
            }
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        for owner in &self.owners {
            if !owner
                .watch
                .wait_exit(deadline.saturating_duration_since(Instant::now()))?
            {
                return Err(std::io::Error::other(
                    "The server did not exit after being killed",
                ));
            }
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn listener_owners(session: u32, port: u16) -> std::io::Result<Vec<i32>> {
    use std::collections::HashSet;
    let mut sockets = HashSet::new();
    for table in ["tcp", "tcp6"] {
        match std::fs::read_to_string(format!("/proc/{session}/net/{table}")) {
            Ok(text) => {
                for line in text.lines().skip(1) {
                    let fields: Vec<_> = line.split_whitespace().collect();
                    if fields.len() > 9
                        && fields[3] == "0A"
                        && fields[1]
                            .rsplit_once(':')
                            .and_then(|(_, value)| u16::from_str_radix(value, 16).ok())
                            == Some(port)
                    {
                        sockets.insert(format!("socket:[{}]", fields[9]));
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && table == "tcp6" => {}
            Err(error) => return Err(error),
        }
    }
    if sockets.is_empty() {
        return Ok(Vec::new());
    }
    let mut pending = vec![session as i32];
    let mut seen = HashSet::new();
    let mut owners = Vec::new();
    while let Some(pid) = pending.pop() {
        if !seen.insert(pid) {
            continue;
        }
        if seen.len() > 4096 {
            return Err(std::io::Error::other(
                "The source pane has too many processes to inspect safely",
            ));
        }
        if !in_session(pid, session) {
            continue;
        }
        // Follow just this Pane's descendants, including children spawned by
        // worker threads. Never scan the machine's process table per Pane.
        if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
            for task in tasks.flatten() {
                if let Ok(children) = std::fs::read_to_string(task.path().join("children")) {
                    pending.extend(
                        children
                            .split_whitespace()
                            .filter_map(|pid| pid.parse::<i32>().ok()),
                    );
                }
            }
        }
        if let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) {
            if fds.flatten().any(|fd| {
                std::fs::read_link(fd.path())
                    .ok()
                    .is_some_and(|path| sockets.contains(path.to_string_lossy().as_ref()))
            }) {
                owners.push(pid);
            }
        }
    }
    Ok(owners)
}

#[cfg(target_os = "macos")]
fn listener_owners(session: u32, port: u16) -> std::io::Result<Vec<i32>> {
    // macOS ships lsof. This explicit, port-scoped lookup is never a watcher
    // or a periodic process scan; kernel session ownership is checked below.
    let output = std::process::Command::new("/usr/sbin/lsof")
        .args(["-nP", "-a", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-Fp"])
        .output()?;
    if !output.status.success() && output.status.code() != Some(1) {
        return Err(std::io::Error::other(
            "Could not inspect the listening process",
        ));
    }
    let mut owners: Vec<_> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix('p')?.parse::<i32>().ok())
        .filter(|pid| in_session(*pid, session))
        .collect();
    owners.sort_unstable();
    owners.dedup();
    Ok(owners)
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn listener_owners(_session: u32, _port: u16) -> std::io::Result<Vec<i32>> {
    Err(std::io::Error::other(
        "Stopping listeners is not supported on this platform",
    ))
}
