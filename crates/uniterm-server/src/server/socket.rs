//! Workspace socket paths, listener binding, the process-lifetime Workspace
//! lock, and the config-file entry points the CLI calls.
//!
//! The socket directory is owner-only and validated on every bind, so a shared
//! `/tmp` fallback can never hand a Workspace to another user.

use super::*;

#[cfg(any(target_os = "android", test))]
use std::ffi::OsString;

/// A process-lifetime claim on one Workspace name.
///
/// Two claims are held for the lifetime of the guard, because the two things
/// a Workspace owns are resolved independently and can disagree:
///
/// - the socket claim, next to the socket, so a live server with an
///   accidentally unlinked socket stays protected (`flock`);
/// - the durable-state claim, inside the state directory, so no other process
///   can ever start a server, or run a maintenance command, against the same
///   event stream and snapshot. `$XDG_RUNTIME_DIR` differs between a desktop
///   login, an SSH session without a PAM session, a systemd user unit, and a
///   test harness, while `$XDG_STATE_HOME` is the same for all of them. A
///   second server that shared only the state directory would, on its clean
///   stop, delete the stream a still-live server keeps appending to.
///
/// The durable claim is a POSIX record lock, which is per process rather than
/// per open file description: the guard is protecting durable files from
/// *other processes*, and one process must be free to re-take the claim of a
/// name it already owns (integration tests bind several Workspaces in one
/// process).
#[derive(Debug)]
pub struct WorkspaceLock {
    _socket_claim: std::fs::File,
    _state_claim: std::fs::File,
}

impl WorkspaceLock {
    /// Claim exclusive ownership of a Workspace until this guard is dropped.
    ///
    /// Maintenance commands use the same claim before changing stopped state,
    /// so a live server with an accidentally unlinked socket remains protected.
    pub fn acquire(socket: &Path) -> std::io::Result<Self> {
        prepare_socket_parent(socket)?;
        let name = socket
            .file_stem()
            .and_then(|value| value.to_str())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "Workspace socket needs a UTF-8 file stem",
                )
            })?;
        let socket_claim = Self::open_claim(&socket.with_extension("lock"))?;
        Self::lock_socket_claim(&socket_claim, name)?;
        let state_path = crate::persist::lock_path(name);
        if let Some(parent) = state_path.parent() {
            crate::persist::ensure_private_dir(parent)?;
        }
        let state_claim = Self::open_claim(&state_path)?;
        Self::set_range(&state_claim, libc::F_WRLCK as _, 0, libc::F_SETLK)
            .map_err(|error| Self::busy_error(error, name, "durable state"))?;
        Ok(Self {
            _socket_claim: socket_claim,
            _state_claim: state_claim,
        })
    }

    pub(super) fn handoff_range(
        &self,
        lock: libc::c_short,
        start: libc::off_t,
        wait: bool,
    ) -> std::io::Result<()> {
        let operation = if wait { libc::F_SETLKW } else { libc::F_SETLK };
        Self::set_range(&self._state_claim, lock, start, operation)
    }

    fn set_range(
        file: &std::fs::File,
        lock: libc::c_short,
        start: libc::off_t,
        operation: libc::c_int,
    ) -> std::io::Result<()> {
        let record = libc::flock {
            l_type: lock,
            l_whence: libc::SEEK_SET as _,
            l_start: start,
            l_len: 0,
            l_pid: 0,
        };
        loop {
            // SAFETY: file and the initialized POSIX record lock live through fcntl.
            if unsafe { libc::fcntl(file.as_raw_fd(), operation, &record) } == 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    pub(super) fn handoff_fds(&self) -> [&std::fs::File; 2] {
        [&self._socket_claim, &self._state_claim]
    }

    fn lock_socket_claim(file: &std::fs::File, name: &str) -> std::io::Result<()> {
        // SAFETY: file owns a valid descriptor for the lifetime of the lock.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == -1 {
            return Err(Self::busy_error(
                std::io::Error::last_os_error(),
                name,
                "socket",
            ));
        }
        Ok(())
    }

    fn verify_claim(file: &std::fs::File, path: &Path) -> std::io::Result<()> {
        let entry = std::fs::symlink_metadata(path).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("Cannot verify Workspace lock {}: {error}", path.display()),
            )
        })?;
        let actual = file.metadata()?;
        if !actual.is_file()
            || !entry.is_file()
            || entry.uid() != unsafe { libc::geteuid() }
            || entry.mode() & 0o777 != 0o600
            || (entry.dev(), entry.ino()) != (actual.dev(), actual.ino())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("Workspace claim identity changed at {}", path.display()),
            ));
        }
        Ok(())
    }

    /// Restore only a genuinely unlinked runtime claim while this engine still
    /// owns the live socket and the whole durable lock. Keep the replacement
    /// on the incumbent if a later step rejects or cancels the handoff.
    pub(super) fn prepare_for_transfer(
        &mut self,
        socket: &Path,
        name: &str,
        listener: (u64, u64),
    ) -> std::io::Result<()> {
        let path = socket.with_extension("lock");
        match Self::verify_claim(&self._socket_claim, &path) {
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && self._socket_claim.metadata()?.nlink() == 0 => {}
            result => return result,
        }
        Self::verify_claim(&self._state_claim, &crate::persist::lock_path(name))?;
        self.handoff_range(libc::F_WRLCK as _, 0, false)?;
        if socket_identity(socket)? != listener {
            return Err(std::io::Error::other(
                "Workspace listener identity changed before lock repair",
            ));
        }
        let parent = path
            .parent()
            .ok_or_else(|| std::io::Error::other("Workspace lock has no parent"))?;
        let directory = std::fs::symlink_metadata(parent)?;
        validate_socket_dir(parent, &directory)?;
        if directory.mode() & 0o022 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Workspace lock directory is writable by another account",
            ));
        }

        // Publish a locked inode without replacing any name created by a
        // racing process. Opening the public path first would leave a window
        // in which another Workspace could acquire our new flock.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let (file, temporary) = loop {
            let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let temporary = parent.join(format!(".uniterm-claim-{}-{serial}", std::process::id()));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)
            {
                Ok(file) => break (file, temporary),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        };
        let publish = (|| {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            Self::lock_socket_claim(&file, name)?;
            std::fs::hard_link(&temporary, &path)?;
            Self::verify_claim(&file, &path)?;
            self._socket_claim = file;
            Ok(())
        })();
        let cleanup = std::fs::remove_file(temporary);
        publish.and(cleanup)
    }

    pub(super) fn prepare_inherited(
        socket: &Path,
        name: &str,
        socket_claim: std::fs::File,
        state_claim: std::fs::File,
    ) -> std::io::Result<Self> {
        let runtime_lock = socket.with_extension("lock");
        if let Err(error) = Self::verify_claim(&socket_claim, &runtime_lock) {
            if error.kind() == std::io::ErrorKind::NotFound && socket_claim.metadata()?.nlink() == 0
            {
                return Err(std::io::Error::new(error.kind(), format!(
                    "{error}. The serving engine must renew its unlinked lock. On older versions, rename the Workspace to an unused name and back, then retry activation."
                )));
            }
            return Err(error);
        }
        Self::verify_claim(&state_claim, &crate::persist::lock_path(name))?;
        let mut record = libc::flock {
            l_type: libc::F_WRLCK as _,
            l_whence: libc::SEEK_SET as _,
            l_start: 0,
            l_len: 1,
            l_pid: 0,
        };
        // SAFETY: F_GETLK reads the current conflicting owner into this record.
        if unsafe { libc::fcntl(state_claim.as_raw_fd(), libc::F_GETLK, &mut record) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if record.l_type != libc::F_WRLCK as libc::c_short
            || record.l_pid <= 1
            || record.l_pid != unsafe { libc::getppid() }
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "candidate parent does not own the Workspace claim",
            ));
        }
        let claim = Self {
            _socket_claim: socket_claim,
            _state_claim: state_claim,
        };
        claim.handoff_range(libc::F_WRLCK as _, 1, false)?;
        Ok(claim)
    }

    fn open_claim(path: &Path) -> std::io::Result<std::fs::File> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        let metadata = file.metadata()?;
        // SAFETY: getuid has no preconditions and does not access memory.
        let uid = unsafe { libc::getuid() };
        if !metadata.is_file() || metadata.uid() != uid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "Workspace lock {} is not a regular file owned by this user",
                    path.display()
                ),
            ));
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }

    fn busy_error(error: std::io::Error, name: &str, claim: &str) -> std::io::Error {
        // `flock` reports EWOULDBLOCK; `fcntl(F_SETLK)` reports EACCES or
        // EAGAIN, which std maps to PermissionDenied or WouldBlock.
        let busy = matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::PermissionDenied
        ) || matches!(error.raw_os_error(), Some(libc::EACCES | libc::EAGAIN));
        if busy {
            std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!(
                    "Workspace '{name}' is already running (another process holds its {claim} claim; its socket may be unavailable or under a different runtime directory)"
                ),
            )
        } else {
            error
        }
    }
}

pub(super) fn prepare_socket_parent(sock_path: &Path) -> std::io::Result<()> {
    let Some(dir) = sock_path.parent() else {
        return Ok(());
    };
    if dir == socket_dir() {
        // Validate the fallback base even when a stale XDG value selected it.
        // SAFETY: getuid has no preconditions.
        if dir == fallback_socket_base(unsafe { libc::getuid() }).join("uniterm") {
            if let Some(fallback_base) = dir.parent() {
                ensure_private_socket_dir(fallback_base)?;
            }
        }
        ensure_private_socket_dir(dir).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("could not prepare Workspace socket directory {dir:?}: {error}"),
            )
        })
    } else {
        std::fs::create_dir_all(dir).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!(
                    "could not create socket directory {}: {error}",
                    dir.display()
                ),
            )
        })
    }
}

pub(super) fn ensure_private_socket_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(metadata) => validate_socket_dir(dir, &metadata)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(dir)?;
            validate_socket_dir(dir, &std::fs::symlink_metadata(dir)?)?;
        }
        Err(error) => return Err(error),
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

pub(super) fn validate_socket_dir(dir: &Path, metadata: &std::fs::Metadata) -> std::io::Result<()> {
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("socket directory {dir:?} is not a real directory"),
        ));
    }
    // SAFETY: getuid has no preconditions and does not access memory.
    let uid = unsafe { libc::getuid() };
    if metadata.uid() != uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("socket directory {dir:?} is not owned by this user"),
        ));
    }
    Ok(())
}

pub(super) fn socket_identity(path: &Path) -> std::io::Result<(u64, u64)> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_socket() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("refusing to replace non-socket path {}", path.display()),
        ));
    }
    Ok((metadata.dev(), metadata.ino()))
}

pub(super) fn remove_socket_if_unchanged(
    path: &Path,
    expected: (u64, u64),
) -> std::io::Result<bool> {
    match socket_identity(path) {
        Ok(current) if current == expected => {
            std::fs::remove_file(path)?;
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

pub(super) fn bind_workspace_listener(path: &Path) -> std::io::Result<UnixListener> {
    for _ in 0..3 {
        match UnixListener::bind(path) {
            Ok(listener) => {
                let identity = socket_identity(path)?;
                if let Err(error) =
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                {
                    drop(listener);
                    let _ = remove_socket_if_unchanged(path, identity);
                    return Err(std::io::Error::new(
                        error.kind(),
                        format!(
                            "could not restrict Workspace socket {} to owner access: {error}",
                            path.display()
                        ),
                    ));
                }
                return Ok(listener);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                let identity = socket_identity(path)?;
                match std::os::unix::net::UnixStream::connect(path) {
                    Ok(_) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::AddrInUse,
                            format!("a Workspace is already listening at {}", path.display()),
                        ));
                    }
                    Err(connect_error)
                        if matches!(
                            connect_error.kind(),
                            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                        ) => {}
                    Err(connect_error) => return Err(connect_error),
                }
                if !remove_socket_if_unchanged(path, identity)? {
                    continue;
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AddrInUse,
        format!("Workspace socket {} changed while binding", path.display()),
    ))
}

#[cfg(any(target_os = "android", test))]
pub(super) fn android_temp_base(
    tmpdir: Option<OsString>,
    prefix: Option<OsString>,
    platform_default: PathBuf,
) -> PathBuf {
    tmpdir
        .map(PathBuf::from)
        .or_else(|| prefix.map(|value| PathBuf::from(value).join("tmp")))
        .unwrap_or(platform_default)
}

pub(super) fn fallback_socket_base(uid: libc::uid_t) -> PathBuf {
    #[cfg(target_os = "android")]
    let temp = android_temp_base(
        std::env::var_os("TMPDIR"),
        std::env::var_os("PREFIX"),
        std::env::temp_dir(),
    );
    #[cfg(not(target_os = "android"))]
    let temp = PathBuf::from("/tmp");

    temp.join(format!("uniterm-{uid}"))
}

// Resolve without creating or repairing the session manager's directory.
// In particular, a stale /run/user/<uid> must not be recursively recreated.
fn runtime_socket_base(dir: &Path) -> std::io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;

    if !dir.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "runtime path must be absolute and nonempty",
        ));
    }
    let metadata = std::fs::symlink_metadata(dir)?;
    validate_socket_dir(dir, &metadata)?;
    if metadata.mode() & 0o022 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "runtime directory must not be writable by other users",
        ));
    }
    // The Uniterm child directory is made owner-only at bind. Do not chmod
    // the session manager's parent, which may also host other applications.
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "runtime path contains NUL",
        )
    })?;
    // SAFETY: path is a live NUL-terminated string; access does not mutate it.
    if unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(dir.to_path_buf())
}

/// Resolve sockets consistently for launch, attach, and discovery.
///
/// An existing, user-owned, writable `$XDG_RUNTIME_DIR` is preferred.
/// Missing or unusable session directories use the same private fallback as
/// an unset variable, with one diagnostic per process and no directory repair.
/// Android uses Termux's `$TMPDIR` or `$PREFIX/tmp`; other hosts use `/tmp`.
/// See `docs/INSTALL.md` for the session-directory lifecycle.
pub fn socket_dir() -> PathBuf {
    // SAFETY: getuid has no preconditions.
    let fallback = || fallback_socket_base(unsafe { libc::getuid() });
    let base = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(value) => match runtime_socket_base(Path::new(&value)) {
            Ok(base) => base,
            Err(error) => {
                use std::sync::atomic::{AtomicBool, Ordering};
                static WARNED: AtomicBool = AtomicBool::new(false);
                let base = fallback();
                if !WARNED.swap(true, Ordering::Relaxed) {
                    // Debug path formatting escapes terminal control bytes.
                    eprintln!(
                        "uniterm: ignoring unusable XDG_RUNTIME_DIR={value:?}: {error}; using {:?}",
                        base.join("uniterm")
                    );
                }
                base
            }
        },
        None => fallback(),
    };
    base.join("uniterm")
}

/// The default socket path for a named server: `<socket_dir>/<name>.sock`.
pub fn default_socket_path(name: &str) -> PathBuf {
    socket_dir().join(format!("{name}.sock"))
}

/// The config file path: `$XDG_CONFIG_HOME/uniterm/uniterm.conf`, falling back
/// to `~/.config/uniterm/uniterm.conf`.
pub fn config_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(dir).join("uniterm").join("uniterm.conf"));
    }
    let home = std::env::var_os("HOME")?;
    Some(
        PathBuf::from(home)
            .join(".config")
            .join("uniterm")
            .join("uniterm.conf"),
    )
}

/// Load the config from disk, or defaults if the file is absent/unreadable.
pub fn load_config() -> Config {
    config_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| Config::parse(&t))
        .unwrap_or_default()
}

/// Convenience entry point used by the CLI: bind, apply config, run to completion.
pub fn run_server(sock_path: &Path, program: &str, args: &[&str]) -> std::io::Result<()> {
    run_server_with_ready(sock_path, program, args, || Ok(()))
}

/// Notify the launcher only after recovery has completed, so large histories
/// can take as long as needed without the launcher killing a healthy server.
/// The callback runs once before entering the event loop and adds no idle work.
pub fn run_server_with_ready(
    sock_path: &Path,
    program: &str,
    args: &[&str],
    ready: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    run_server_with_startup(sock_path, program, args, false, ready)
}

/// Start under the normal Workspace ownership lock, optionally refusing all existing state.
/// A creation request must never revive a previous Workspace with the requested name.
pub fn run_server_with_startup(
    sock_path: &Path,
    program: &str,
    args: &[&str],
    require_new: bool,
    ready: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    let workspace = sock_path
        .file_stem()
        .and_then(|value| value.to_str())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Workspace socket needs a UTF-8 file stem",
            )
        })?;
    uniterm_proto::validate_workspace_name(workspace).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid Workspace name '{workspace}': {error}"),
        )
    })?;
    let (mut server, mut poll) =
        Server::bind_for_recovery(sock_path, program, 80, 24, false, require_new)?;
    server.workspace_catalog_enabled = true;
    let config = load_config();
    let restore = config.restore;
    server.set_config(config);
    if let Err(error) = server
        .recover_workspace(poll.registry(), restore, args)
        .and_then(|()| ready())
    {
        let panes = server.panes.len();
        let deferred = server.cold_restore.len();
        server.retire_all_ptys(&mut poll);
        server.record_exit_diagnostic("recovery", &error, panes, deferred);
        return Err(error);
    }
    server.run(&mut poll)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_lock_repair_requires_the_original_listener_and_durable_claim() {
        use super::super::reaper::common;
        common::isolate_state();
        let dir = common::temp_dir("repair-lock");
        let name = common::unique_workspace_name();
        let socket = dir.join(format!("{name}.sock"));
        let mut claim = WorkspaceLock::acquire(&socket).unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let identity = socket_identity(&socket).unwrap();
        let path = socket.with_extension("lock");
        let moved = path.with_extension("moved");
        std::fs::rename(&path, &moved).unwrap();
        assert!(claim
            .prepare_for_transfer(&socket, &name, identity)
            .is_err());
        assert!(!path.exists());
        std::fs::remove_file(moved).unwrap();
        assert!(claim.prepare_for_transfer(&socket, &name, (0, 0)).is_err());
        assert!(!path.exists());

        let durable = crate::persist::lock_path(&name);
        std::fs::remove_file(&durable).unwrap();
        assert!(claim
            .prepare_for_transfer(&socket, &name, identity)
            .is_err());
        assert!(!path.exists());
        assert!(!durable.exists());
    }

    #[test]
    fn android_temp_base_prefers_termux_environment() {
        let prefix = OsString::from("/data/data/com.termux/files/usr");
        let tmpdir = OsString::from("/data/data/com.termux/files/usr/tmp-custom");
        let platform_default = PathBuf::from("/data/local/tmp");

        assert_eq!(
            android_temp_base(
                Some(tmpdir.clone()),
                Some(prefix.clone()),
                platform_default.clone(),
            ),
            PathBuf::from(tmpdir)
        );
        assert_eq!(
            android_temp_base(None, Some(prefix.clone()), platform_default.clone()),
            PathBuf::from(prefix).join("tmp")
        );
        assert_eq!(
            android_temp_base(None, None, platform_default.clone()),
            platform_default
        );
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn non_android_socket_fallback_remains_in_global_tmp() {
        assert_eq!(
            fallback_socket_base(1234),
            PathBuf::from("/tmp/uniterm-1234")
        );
    }

    fn socket_test_dir(label: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "uniterm-socket-{label}-{}-{nonce}",
            std::process::id()
        ))
    }

    #[test]
    fn runtime_base_validation_does_not_create_or_repair_session_directories() {
        let dir = socket_test_dir("runtime");
        assert!(runtime_socket_base(&dir).is_err());
        assert!(!dir.exists());
        assert!(runtime_socket_base(Path::new("")).is_err());
        assert!(runtime_socket_base(Path::new("relative/runtime")).is_err());

        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(runtime_socket_base(&dir).unwrap(), dir);
        assert!(!dir.join("uniterm").exists());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(runtime_socket_base(&dir).is_err());
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o777);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        // SAFETY: getuid has no preconditions.
        if unsafe { libc::getuid() } != 0 {
            assert!(runtime_socket_base(Path::new("/")).is_err());
        }
        let file = dir.join("file");
        std::fs::write(&file, b"keep").unwrap();
        assert!(runtime_socket_base(&file).is_err());
        let link = dir.join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(runtime_socket_base(&link).is_err());
        // Root bypasses DAC permissions, so this assertion applies to users.
        if unsafe { libc::getuid() } != 0 {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            assert!(runtime_socket_base(&dir).is_err());
            assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o500);
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn socket_paths_are_owner_only_and_live_listeners_are_not_replaced() {
        let dir = socket_test_dir("permissions");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_socket_dir(&dir).unwrap();
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let path = dir.join("secure.sock");
        let listener = bind_workspace_listener(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let error = bind_workspace_listener(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
        assert!(std::os::unix::net::UnixStream::connect(&path).is_ok());

        drop(listener);
        // Parallel PTY tests can briefly inherit this CLOEXEC descriptor
        // between fork and exec. Wait for those references to retire too.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let replacement = loop {
            match bind_workspace_listener(&path) {
                Ok(listener) => break listener,
                Err(error)
                    if error.kind() == std::io::ErrorKind::AddrInUse
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("closed listener was not released: {error}"),
            }
        };
        drop(replacement);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn socket_binding_never_removes_a_non_socket_file() {
        let dir = socket_test_dir("regular-file");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("keep.sock");
        std::fs::write(&path, b"user data").unwrap();
        assert!(bind_workspace_listener(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"user data");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
#[path = "live_update_test.rs"]
mod live_update_test;

#[cfg(test)]
#[path = "handoff_transaction_test.rs"]
mod handoff_transaction_test;
