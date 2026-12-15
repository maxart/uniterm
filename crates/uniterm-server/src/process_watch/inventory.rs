//! Explicit recovery inspection of direct PTY children of a proven Workspace owner.
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use uniterm_core::PaneId;

/// A point-in-time observation of a controlling-terminal session leader. The
/// leader may have exec'd another program since its shell was launched.
#[derive(serde::Serialize)]
pub struct PaneProcess {
    /// Kernel parent whose Workspace ownership the caller verifies around the scan.
    pub server_pid: i32,
    /// Session leader PID, which also names its original process group.
    pub session_leader_pid: i32,
    /// Foreground job-control group observed for that terminal.
    pub foreground_pgid: Option<i32>,
    /// UTC time at which the second process-identity check succeeded.
    pub observed_at_ms: u64,
    /// Distinguishes kernel evidence from persisted agent and layout history.
    pub source: &'static str,
}

#[derive(PartialEq, Eq)]
struct Identity {
    parent: i32,
    session: i32,
    group: i32,
    tty: u64,
    started: (u64, u64),
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn children(owner: i32) -> io::Result<BTreeSet<i32>> {
    let mut children = BTreeSet::new();
    for thread in std::fs::read_dir(format!("/proc/{owner}/task"))? {
        let path = thread?.path().join("children");
        match std::fs::read_to_string(path) {
            Ok(ids) => {
                children.extend(ids.split_whitespace().filter_map(|s| s.parse::<i32>().ok()))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(children)
}

#[cfg(target_os = "macos")]
fn children(owner: i32) -> io::Result<BTreeSet<i32>> {
    let mut ids = vec![0i32; 256];
    loop {
        // SAFETY: libproc writes only to this initialized PID array.
        let n = unsafe {
            libc::proc_listchildpids(
                owner,
                ids.as_mut_ptr().cast(),
                std::mem::size_of_val(ids.as_slice()) as i32,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if (n as usize) < ids.len() {
            return Ok(ids[..n as usize]
                .iter()
                .copied()
                .filter(|id| *id > 1)
                .collect());
        }
        if ids.len() >= 65536 {
            return Err(io::Error::other("too many direct children"));
        }
        ids.resize(ids.len() * 2, 0);
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn identity(pid: i32) -> Option<(Identity, Option<i32>)> {
    let bytes = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let end = bytes.iter().rposition(|b| *b == b')')?;
    let mut fields = std::str::from_utf8(&bytes[end + 1..])
        .ok()?
        .split_ascii_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    let parent = fields.next()?.parse().ok()?;
    let group = fields.next()?.parse().ok()?;
    let session = fields.next()?.parse().ok()?;
    let tty = fields.next()?.parse::<i32>().ok()? as u32 as u64;
    let foreground = fields.next()?.parse::<i32>().ok()?.max(0);
    let start = fields.nth(13)?.parse().ok()?; // field 22 follows foreground field 8
    Some((
        Identity {
            parent,
            session,
            group,
            tty,
            started: (start, 0),
        },
        (foreground > 1).then_some(foreground),
    ))
}

#[cfg(target_os = "macos")]
fn identity(pid: i32) -> Option<(Identity, Option<i32>)> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>();
    // SAFETY: the flavor and buffer size match; no fields are read on a short result.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size as i32,
        )
    };
    if n != size as i32 {
        return None;
    }
    // SAFETY: the kernel initialized the entire structure above.
    let info = unsafe { info.assume_init() };
    if info.pbi_pid != pid as u32 || info.e_tdev == u32::MAX {
        return None;
    }
    // SAFETY: getsid is a read-only process lookup.
    let session = unsafe { libc::getsid(pid) };
    let foreground = i32::try_from(info.e_tpgid).ok().filter(|id| *id > 1);
    Some((
        Identity {
            parent: info.pbi_ppid as i32,
            group: info.pbi_pgid as i32,
            session,
            tty: u64::from(info.e_tdev),
            started: (info.pbi_start_tvsec, info.pbi_start_tvusec),
        },
        foreground,
    ))
}

fn pane_identity(env: &[u8], socket: &Path) -> Option<PaneId> {
    let mut pane = None;
    let mut owner = None;
    for entry in env.split(|&b| b == 0).take_while(|entry| !entry.is_empty()) {
        if let Some(value) = entry.strip_prefix(b"UNITERM_SOCKET=") {
            if owner.replace(value).is_some() {
                return None;
            }
        } else if let Some(value) = entry.strip_prefix(b"UNITERM_PANE_ID=") {
            let n = std::str::from_utf8(value).ok()?.parse::<u64>().ok()?;
            if n == 0 || pane.replace(PaneId(n)).is_some() {
                return None;
            }
        }
    }
    (owner? == socket.as_os_str().as_bytes()).then_some(pane?)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn pane_at(pid: i32, socket: &Path) -> Option<PaneId> {
    use std::io::Read as _;
    const LIMIT: u64 = 2 * 1024 * 1024;
    let file = std::fs::File::open(format!("/proc/{pid}/environ")).ok()?;
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > LIMIT {
        return None;
    }
    pane_identity(&bytes, socket)
}

#[cfg(target_os = "macos")]
fn pane_at(pid: i32, socket: &Path) -> Option<PaneId> {
    let bytes = super::kernel_args(pid)?;
    pane_identity(darwin_environment(&bytes)?, socket)
}

#[cfg(any(target_os = "macos", test))]
fn darwin_environment(bytes: &[u8]) -> Option<&[u8]> {
    let argc = usize::try_from(i32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?)).ok()?;
    let mut rest = bytes.get(4..)?;
    rest = &rest[rest.iter().position(|b| *b == 0)? + 1..];
    rest = &rest[rest.iter().position(|b| *b != 0)?..];
    for _ in 0..argc {
        rest = &rest[rest.iter().position(|b| *b == 0)? + 1..];
    }
    Some(rest)
}

fn inspect(
    owner: i32,
    pid: i32,
    socket: &Path,
    mut identity: impl FnMut(i32) -> Option<(Identity, Option<i32>)>,
    pane_at: impl FnOnce(i32, &Path) -> Option<PaneId>,
) -> Option<(PaneId, PaneProcess)> {
    let (first, _) = identity(pid)?;
    if first.parent != owner || first.session != pid || first.group != pid || first.tty == 0 {
        return None;
    }
    let pane = pane_at(pid, socket)?;
    let (second, foreground) = identity(pid)?;
    if first != second {
        return None;
    }
    let observed_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis() as u64;
    Some((
        pane,
        PaneProcess {
            server_pid: owner,
            session_leader_pid: pid,
            foreground_pgid: foreground,
            observed_at_ms,
            source: "kernel_direct_pty_session",
        },
    ))
}

/// Inspect only direct children. A matching start identity, session, terminal
/// and inherited Pane/socket pair must survive a second kernel lookup.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
pub fn direct_panes(owner: i32, socket: &Path) -> io::Result<BTreeMap<PaneId, PaneProcess>> {
    let mut rows = BTreeMap::new();
    let mut ambiguous = BTreeSet::new();
    for pid in children(owner)? {
        let Some((pane, observation)) = inspect(owner, pid, socket, identity, pane_at) else {
            continue;
        };
        if rows.insert(pane, observation).is_some() {
            ambiguous.insert(pane);
        }
    }
    for pane in ambiguous {
        rows.remove(&pane);
    }
    Ok(rows)
}

/// Unsupported kernels have no verified read-only inventory mechanism here.
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
pub fn direct_panes(_: i32, _: &Path) -> io::Result<BTreeMap<PaneId, PaneProcess>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "kernel Pane inspection unavailable",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn darwin_argv_cannot_impersonate_environment_and_reused_pids_change_identity() {
        let mut bytes = 2i32.to_ne_bytes().to_vec();
        bytes.extend_from_slice(b"/bin/sh\0\0/bin/sh\0UNITERM_PANE_ID=99\0UNITERM_SOCKET=/run/dev.sock\0UNITERM_PANE_ID=8\0");
        assert_eq!(
            pane_identity(
                darwin_environment(&bytes).unwrap(),
                Path::new("/run/dev.sock")
            ),
            Some(PaneId(8))
        );
        let first = Identity {
            parent: 3,
            session: 9,
            group: 9,
            tty: 123,
            started: (800, 1),
        };
        let reused = Identity {
            started: (801, 1),
            ..first
        };
        let mut samples = [(first, Some(9)), (reused, Some(9))].into_iter();
        let observation = inspect(
            3,
            9,
            Path::new("/run/dev.sock"),
            |_| samples.next(),
            |_, _| Some(PaneId(8)),
        );
        assert!(observation.is_none());
    }
    #[test]
    fn ambiguous_foreign_or_absent_ownership_never_identifies_a_pane() {
        let socket = Path::new("/run/dev.sock");
        assert_eq!(
            pane_identity(
                b"OTHER=ignored\0UNITERM_PANE_ID=8\0UNITERM_SOCKET=/run/dev.sock\0",
                socket
            ),
            Some(PaneId(8))
        );
        for env in [
            b"UNITERM_SOCKET=/run/other.sock\0UNITERM_PANE_ID=8\0".as_slice(),
            b"UNITERM_SOCKET=/run/dev.sock\0",
            b"UNITERM_PANE_ID=8\0UNITERM_PANE_ID=9\0UNITERM_SOCKET=/run/dev.sock\0",
        ] {
            assert_eq!(pane_identity(env, socket), None);
        }
    }
}
