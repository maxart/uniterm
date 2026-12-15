//! One local, owner-only endpoint per Workspace. Authenticate its owner before
//! sending input, including when another process has pre-created the pipe name.
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::{size_of, size_of_val};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use mio::windows::NamedPipe;
use uniterm_proto::{encode_frame, ClientMessage, FrameDecoder, ServerMessage};
use windows_sys::Win32::{
    Foundation::{
        GetLastError, LocalFree, ERROR_ALREADY_EXISTS, ERROR_IO_PENDING, ERROR_PIPE_BUSY, HANDLE,
        INVALID_HANDLE_VALUE,
    },
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetSecurityInfo, SE_KERNEL_OBJECT,
        },
        GetTokenInformation, TokenIntegrityLevel, TokenUser, OWNER_SECURITY_INFORMATION, PSID,
        SECURITY_ATTRIBUTES, SID_AND_ATTRIBUTES, TOKEN_INFORMATION_CLASS, TOKEN_QUERY,
    },
    Storage::FileSystem::{
        ReadFile, WriteFile, FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_FIRST_PIPE_INSTANCE,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, SECURITY_ANONYMOUS,
        SECURITY_SQOS_PRESENT,
    },
    System::{
        Pipes::{
            CreateNamedPipeW, GetNamedPipeServerProcessId, WaitNamedPipeW,
            PIPE_REJECT_REMOTE_CLIENTS, PIPE_UNLIMITED_INSTANCES,
        },
        Threading::{
            CreateEventW, CreateMutexW, GetCurrentProcess, OpenProcess, OpenProcessToken,
            PROCESS_QUERY_LIMITED_INFORMATION,
        },
        IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED},
    },
};

struct LocalAllocation(*mut c_void);
impl LocalAllocation {
    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}
impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: Windows returned this allocation for the caller to LocalFree.
        unsafe { LocalFree(self.0) };
    }
}

fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text = null_mut();
    // SAFETY: the caller supplies a SID backed by a live token or security descriptor.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _allocation = LocalAllocation(text.cast());
    // SAFETY: ConvertSidToStringSidW returns a NUL-terminated UTF-16 SID.
    let slice = unsafe {
        let mut len = 0;
        while *text.add(len) != 0 {
            len += 1;
        }
        std::slice::from_raw_parts(text, len)
    };
    String::from_utf16(slice).map_err(io::Error::other)
}

fn open_token(process: HANDLE) -> io::Result<OwnedHandle> {
    let mut token = null_mut();
    // SAFETY: query-only access on the supplied live process handle.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken returned a new owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

fn token_sid(token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS) -> io::Result<String> {
    // Both TOKEN_USER and TOKEN_MANDATORY_LABEL start with SID_AND_ATTRIBUTES.
    // The rest of this aligned buffer holds the variable-size SID.
    let mut buffer = [0usize; 32];
    let mut used = 0;
    // SAFETY: these two token information classes have this layout; the API
    // initializes the supplied writable storage or fails without dereference.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            class,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut used,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the SID in the returned structure lives in buffer until converted.
    sid_text(unsafe { (*buffer.as_ptr().cast::<SID_AND_ATTRIBUTES>()).Sid })
}

struct Identity {
    user: String,
    integrity: String,
}
impl Identity {
    fn current() -> io::Result<Self> {
        // SAFETY: this pseudo-handle is valid for our process lifetime.
        let token = open_token(unsafe { GetCurrentProcess() })?;
        Ok(Self {
            user: token_sid(&token, TokenUser)?,
            integrity: token_sid(&token, TokenIntegrityLevel)?,
        })
    }

    fn verify_owner(&self, handle: HANDLE) -> io::Result<()> {
        let mut owner = null_mut();
        let mut descriptor = null_mut();
        // SAFETY: the live kernel object and writable outputs remain valid.
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let _allocation = LocalAllocation(descriptor);
        if owner.is_null() || sid_text(owner)? != self.user {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Workspace endpoint belongs to another Windows account",
            ));
        }
        Ok(())
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

pub(super) struct Endpoint {
    name: String,
    identity: Identity,
}

impl Endpoint {
    pub(super) fn new(workspace: &str) -> io::Result<Self> {
        uniterm_proto::validate_workspace_name(workspace).map_err(io::Error::other)?;
        let identity = Identity::current()?;
        let prefix = pipe_prefix(&identity);
        // Preserve case-sensitive Workspace identity on a case-insensitive transport.
        use std::fmt::Write as _;
        let mut name = format!(r"\\.\pipe\{prefix}");
        for byte in workspace.bytes() {
            let _ = write!(name, "{byte:02x}");
        }
        Ok(Self { name, identity })
    }

    /// The kernel removes this discovery entry when the process exits, even
    /// after a crash. Keep it open only for the lifetime of a live server.
    pub(super) fn publish(&self) -> io::Result<File> {
        let directory = catalog_dir();
        std::fs::create_dir_all(&directory)?;
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(directory.join(self.name.trim_start_matches(r"\\.\pipe\")))
    }

    fn security(&self) -> io::Result<LocalAllocation> {
        let mut descriptor = null_mut();
        // The OS checks this integrity label before the DACL. A lower-integrity
        // process sharing this user SID cannot send keystrokes to an elevated shell.
        let sddl = wide(&format!(
            "O:{user}D:P(A;;GA;;;{user})S:(ML;;NRNW;;;{level})",
            user = self.identity.user,
            level = self.identity.integrity
        ));
        // SAFETY: SDDL and all output pointers remain valid through the call.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(LocalAllocation(descriptor))
    }

    pub(super) fn claim(&self) -> io::Result<OwnedHandle> {
        let security = self.security()?;
        let name = wide(&format!(
            r"Global\{}",
            self.name.trim_start_matches(r"\\.\pipe\")
        ));
        // SAFETY: the name and the owning descriptor live through CreateMutexW.
        // A named kernel object reserves the entire logical Workspace while
        // individual IOCP pipe instances connect and retire.
        let handle = unsafe { CreateMutexW(&security.attributes(), 0, name.as_ptr()) };
        // SAFETY: capture the creating thread's status before any further API call.
        let status = unsafe { GetLastError() };
        if handle.is_null() {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        // SAFETY: CreateMutexW returned a new owned reference in either case.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        if status == ERROR_ALREADY_EXISTS {
            self.identity.verify_owner(handle.as_raw_handle())?;
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Windows Workspace already running",
            ));
        }
        Ok(handle)
    }

    pub(super) fn listen(&self, first: bool) -> io::Result<NamedPipe> {
        let security = self.security()?;
        let attrs = security.attributes();
        let flags = PIPE_ACCESS_DUPLEX
            | FILE_FLAG_OVERLAPPED
            | if first {
                FILE_FLAG_FIRST_PIPE_INSTANCE
            } else {
                0
            };
        // SAFETY: the system copies the descriptor, name and attributes.
        let handle = unsafe {
            CreateNamedPipeW(
                wide(&self.name).as_ptr(),
                flags,
                PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                65536,
                65536,
                1000,
                &attrs,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: ownership of a new overlapped pipe transfers exactly once.
        Ok(unsafe { NamedPipe::from_raw_handle(handle) })
    }

    fn open_available(&self, deadline: Instant) -> io::Result<Pipe> {
        loop {
            match self.open() {
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {}
                result => return result,
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            // SAFETY: wait on this NUL-terminated name only while its existing
            // server is busy. A disappearance returns immediately to the caller.
            if unsafe {
                WaitNamedPipeW(
                    wide(&self.name).as_ptr(),
                    left.as_millis().clamp(1, u32::MAX as u128 - 1) as u32,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
    }

    fn open(&self) -> io::Result<Pipe> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS)
            .open(&self.name)?;
        self.identity.verify_owner(file.as_raw_handle())?;
        let pipe = Pipe::new(file)?;
        // A higher-integrity client must also reject a lower-integrity server
        // that created its predictable name before the legitimate server.
        let pid = pipe.server_pid()?;
        // SAFETY: request query-only access to the kernel-reported pipe owner.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: OpenProcess returned a fresh owned handle.
        let process = unsafe { OwnedHandle::from_raw_handle(process) };
        let token = open_token(process.as_raw_handle())?;
        if token_sid(&token, TokenIntegrityLevel)? != self.identity.integrity {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Workspace endpoint has a different Windows integrity level",
            ));
        }
        Ok(pipe)
    }
}

/// A native Workspace stream. Clones can read and write concurrently using
/// independent OVERLAPPED events, including while waiting on idle terminal input.
pub struct Pipe {
    file: File,
    event: OwnedHandle,
    deadline: Option<Instant>,
}
impl Pipe {
    fn new(file: File) -> io::Result<Self> {
        // SAFETY: create a new unnamed, non-inheritable manual-reset event.
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            file,
            deadline: None,
            // SAFETY: CreateEventW returned an independently owned event.
            event: unsafe { OwnedHandle::from_raw_handle(event) },
        })
    }
    /// Duplicate the duplex handle with a private event for another I/O lane.
    pub fn try_clone(&self) -> io::Result<Self> {
        Self::new(self.file.try_clone()?)
    }

    /// Bound explicit CLI queries by wall-clock time across partial frames.
    /// Interactive attachment uses the default unbounded kernel wait.
    pub fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    /// Identify the kernel-verified server on this connected pipe, including
    /// when two separate launchers raced to create the same Workspace.
    pub fn server_pid(&self) -> io::Result<u32> {
        let mut pid = 0;
        // SAFETY: the connected client handle and writable output remain live.
        if unsafe { GetNamedPipeServerProcessId(self.file.as_raw_handle(), &mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(pid)
    }

    fn query(&mut self, request: ClientMessage, deadline: Instant) -> io::Result<ServerMessage> {
        self.deadline = Some(deadline);
        self.write_all(&encode_frame(&request))?;
        let mut buf = [0; 4096];
        let mut decoder = FrameDecoder::with_max_frame(uniterm_proto::CONTROL_MAX_FRAME_BYTES);
        loop {
            let n = self.read(&mut buf)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            decoder.push(&buf[..n]);
            if let Some(reply) = decoder
                .decode_server()
                .map_err(|_| io::ErrorKind::InvalidData)?
            {
                self.deadline = None;
                return Ok(reply);
            }
        }
    }

    fn transfer(&mut self, op: impl FnOnce(HANDLE, *mut OVERLAPPED) -> i32) -> io::Result<usize> {
        if self.deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let handle = self.file.as_raw_handle();
        let mut overlapped = OVERLAPPED {
            hEvent: self.event.as_raw_handle(),
            ..Default::default()
        };
        let mut transferred = 0;
        if op(handle, &mut overlapped) == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(error);
            }
            if let Some(deadline) = self.deadline {
                let millis = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(u32::MAX as u128 - 1) as u32;
                // SAFETY: keep both the buffer and OVERLAPPED alive through
                // cancellation when an explicit catalog probe times out.
                if unsafe {
                    GetOverlappedResultEx(handle, &overlapped, &mut transferred, millis, 0)
                } == 0
                {
                    let error = io::Error::last_os_error();
                    // SAFETY: cancel this operation only, then wait until the
                    // kernel has released its borrowed buffer and stack state.
                    unsafe {
                        CancelIoEx(handle, &overlapped);
                        GetOverlappedResult(handle, &overlapped, &mut transferred, 1);
                    }
                    return Err(error);
                }
                return Ok(transferred as usize);
            }
        }
        // SAFETY: the buffer and OVERLAPPED outlive completion, including pending I/O.
        if unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(transferred as usize)
    }
}

impl Read for Pipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // SAFETY: transfer waits for completion before the borrowed buffer is released.
        self.transfer(|handle, ov| unsafe {
            ReadFile(
                handle,
                buf.as_mut_ptr(),
                buf.len().min(u32::MAX as usize) as u32,
                null_mut(),
                ov,
            )
        })
        .or_else(|error| {
            if error.kind() == io::ErrorKind::BrokenPipe {
                Ok(0)
            } else {
                Err(error)
            }
        })
    }
}
impl Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // SAFETY: transfer waits for completion before the borrowed buffer is released.
        self.transfer(|handle, ov| unsafe {
            WriteFile(
                handle,
                buf.as_ptr(),
                buf.len().min(u32::MAX as usize) as u32,
                null_mut(),
                ov,
            )
        })
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Connect only to an existing Workspace owned by the caller's Windows user SID.
pub fn connect(workspace: &str) -> io::Result<Pipe> {
    Endpoint::new(workspace)?.open_available(Instant::now() + Duration::from_millis(800))
}

enum Startup<'a> {
    Existing,
    Starting,
    Candidate(&'a super::DetachedServer, bool),
}

fn closing_endpoint(error: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{
        ERROR_HANDLES_CLOSED, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED,
    };
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof
    ) || error.raw_os_error().is_some_and(|code| {
        matches!(
            code as u32,
            ERROR_HANDLES_CLOSED | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA
        )
    })
}

/// Wait within a launch deadline for an independently started test or service.
pub fn wait_for_server(workspace: &str, timeout: Duration) -> io::Result<Pipe> {
    wait_for_endpoint(workspace, timeout, Startup::Starting)
}

/// Wait for a busy listener, returning NotFound as soon as its host has stopped.
pub fn wait_for_existing(workspace: &str, timeout: Duration) -> io::Result<Pipe> {
    wait_for_endpoint(workspace, timeout, Startup::Existing)
}

/// Wait for a newly launched host and detect startup failure using the kernel.
pub fn wait_for_launch(
    workspace: &str,
    timeout: Duration,
    child: &super::DetachedServer,
    require_new: bool,
) -> io::Result<Pipe> {
    wait_for_endpoint(workspace, timeout, Startup::Candidate(child, require_new))
}

fn wait_for_endpoint(workspace: &str, timeout: Duration, mode: Startup<'_>) -> io::Result<Pipe> {
    let start = Instant::now();
    loop {
        let detail = match Endpoint::new(workspace)
            .and_then(|endpoint| endpoint.open_available(start + timeout))
        {
            Ok(mut pipe) => {
                // A reply proves ConPTY boot completed and the core is serving.
                match pipe.query(ClientMessage::ListInfo, start + timeout) {
                    Ok(ServerMessage::Info {
                        windows: 1..,
                        panes: 1..,
                    }) => return Ok(pipe),
                    Ok(ServerMessage::Exited | ServerMessage::Detached) => {
                        io::ErrorKind::UnexpectedEof.into()
                    }
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "unexpected Workspace startup reply",
                        ))
                    }
                    Err(err) if closing_endpoint(&err) => err,
                    Err(err) => return Err(err),
                }
            }
            Err(err) => err,
        };
        if detail.kind() == io::ErrorKind::NotFound && matches!(mode, Startup::Existing) {
            return Err(detail);
        }
        if detail.kind() != io::ErrorKind::NotFound
            && !closing_endpoint(&detail)
            && detail.raw_os_error() != Some(ERROR_PIPE_BUSY as i32)
        {
            return Err(detail);
        }
        let left = timeout.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Windows Workspace did not become ready",
            ));
        }
        let retry = left.min(Duration::from_millis(20));
        if let Startup::Candidate(child, require_new) = mode {
            if let Some(code) = child.wait_for_exit(retry)? {
                if code != ERROR_ALREADY_EXISTS {
                    return Err(io::Error::other(format!(
                        "serve exited with status {code} before it became ready"
                    )));
                }
                if require_new {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "workspace already running",
                    ));
                }
                // A concurrent creator won. Keep waiting for that server.
            } else {
                continue;
            }
        }
        // Startup-only backoff, including when an instance has just closed.
        // The normal attachment and server loops never poll for process state.
        std::thread::sleep(retry);
    }
}

// Keep discovery local to this user's runtime namespace. This avoids
// enumerating every service's named pipes on machines with large fleets.
fn runtime_override() -> Option<std::ffi::OsString> {
    // When WSLENV forwards both namespaces a drive-less Linux path must
    // never resolve relative to the Windows caller's current drive.
    ["UNITERM_WINDOWS_RUNTIME_DIR", "XDG_RUNTIME_DIR"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|dir| std::path::Path::new(dir).is_absolute())
}

fn catalog_dir() -> std::path::PathBuf {
    runtime_override()
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("uniterm")
        .join("workspaces")
}

fn pipe_prefix(identity: &Identity) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(&identity.user);
    hash.update([0]);
    hash.update(&identity.integrity);
    // Honor an explicit runtime namespace, including isolated integration tests.
    if let Some(runtime) = runtime_override() {
        hash.update([0]);
        hash.update(runtime.as_encoded_bytes());
    }
    format!("uniterm-{:x}-", hash.finalize())
}

/// Enumerate live native Workspaces on explicit discovery. Validate the owner
/// of every active endpoint, even if its public pipe name has our SID prefix.
pub fn list_workspaces() -> io::Result<Vec<uniterm_proto::WorkspaceInfo>> {
    Ok(scan_projects(false)?
        .into_iter()
        .map(|(workspace, _)| workspace)
        .collect())
}

/// Confirm each discovered Workspace and its Project in a single bounded
/// exchange, so a catalog refresh never competes with its own second connection.
pub fn list_projects() -> io::Result<Vec<(uniterm_proto::WorkspaceInfo, uniterm_proto::ProjectInfo)>>
{
    scan_projects(true)
}

/// Read names for interactive completion without opening or cleaning up pipes.
/// A discovery entry is a suggestion. Connecting still authenticates its owner.
pub fn workspace_name_hints() -> io::Result<Vec<String>> {
    let prefix = pipe_prefix(&Identity::current()?);
    let entries = match std::fs::read_dir(catalog_dir()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut names: Vec<_> = entries
        .flatten()
        .filter_map(|entry| discovery_name(&entry.file_name(), &prefix))
        .collect();
    names.sort();
    Ok(names)
}

fn discovery_name(filename: &std::ffi::OsStr, prefix: &str) -> Option<String> {
    let suffix = filename.to_str()?.strip_prefix(prefix)?;
    if suffix.len() > 2 * uniterm_proto::MAX_WORKSPACE_NAME_BYTES
        || !suffix.is_ascii()
        || suffix.len() % 2 != 0
    {
        return None;
    }
    let bytes = (0..suffix.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&suffix[i..i + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let name = String::from_utf8(bytes).ok()?;
    uniterm_proto::validate_workspace_name(&name).ok()?;
    Some(name)
}

fn scan_projects(
    require_complete: bool,
) -> io::Result<Vec<(uniterm_proto::WorkspaceInfo, uniterm_proto::ProjectInfo)>> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let prefix = pipe_prefix(&Identity::current()?);
    let mut names = Vec::new();
    let entries = match std::fs::read_dir(catalog_dir()) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(names),
        Err(err) => return Err(err),
    };
    for entry in entries {
        if Instant::now() >= deadline || names.len() == 2048 {
            if require_complete {
                return Err(io::Error::other(
                    "incomplete Windows Workspace discovery: scan budget reached",
                ));
            }
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if require_complete => return Err(e),
            Err(_) => continue,
        };
        let Some(name) = discovery_name(&entry.file_name(), &prefix) else {
            continue;
        };
        let until = deadline.min(Instant::now() + Duration::from_millis(800));
        match query_project(&name, until) {
            Ok(project) => names.push((
                uniterm_proto::WorkspaceInfo {
                    name,
                    windows: 1,
                    projects: 1,
                    panes: 1,
                    running: true,
                },
                project,
            )),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // A power loss may leave an empty discovery entry. Exclusive
                // open cannot succeed while a new publisher holds the entry.
                // Never follow a reparse point during this conditional unlink.
                if let Err(e) = OpenOptions::new()
                    .write(true)
                    .share_mode(0)
                    .custom_flags(FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(entry.path())
                {
                    // A publisher may still own the entry during a shutdown
                    // or a race to open the replacement pipe. Discovery has no
                    // authoritative evidence that the Workspace disappeared.
                    if require_complete && e.kind() != io::ErrorKind::NotFound {
                        return Err(e);
                    }
                }
            }
            Err(e) if require_complete => return Err(e),
            Err(_) => {}
        }
    }
    names.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    Ok(names)
}

/// Fetch the actual project name and native root while the caller is
/// discovering Workspaces. A busy host cannot hold the catalog indefinitely.
pub fn project(workspace: &str) -> io::Result<uniterm_proto::ProjectInfo> {
    query_project(workspace, Instant::now() + Duration::from_millis(800))
}

fn query_project(workspace: &str, deadline: Instant) -> io::Result<uniterm_proto::ProjectInfo> {
    let mut stream = Endpoint::new(workspace)?.open_available(deadline)?;
    if let ServerMessage::Workspace {
        name,
        active_project,
        projects,
    } = stream.query(ClientMessage::WorkspaceState, deadline)?
    {
        if name == workspace {
            if let Some(project) = projects.into_iter().find(|p| p.id == active_project) {
                return Ok(project);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid Windows WorkspaceState reply",
    ))
}
