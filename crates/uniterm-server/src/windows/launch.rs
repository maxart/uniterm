//! Detach the native Workspace from its caller's console and pipe handles.
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null;
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, GetExitCodeProcess, TerminateProcess, WaitForSingleObject,
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, PROCESS_INFORMATION,
    STARTF_USESTDHANDLES, STARTUPINFOW,
};

/// Retain the exact candidate until its named pipe has authenticated its PID.
pub struct DetachedServer {
    process: OwnedHandle,
    id: u32,
}

impl DetachedServer {
    /// A detached Workspace may outlive a CLI invoked through a pipeline.
    /// Disabling handle inheritance ensures the server cannot keep that pipe open.
    pub fn start(workspace: &str) -> io::Result<Self> {
        uniterm_proto::validate_workspace_name(workspace)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let exe: Vec<_> = std::env::current_exe()?
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        // lpApplicationName selects this executable. argv[0] is fixed and the
        // validated Workspace name contains only ASCII letters, digits, .-_.
        let args: Vec<_> = format!("ut.exe --serve-detached {workspace}")
            .encode_utf16()
            .chain([0])
            .collect();
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            // Leave all three std handles explicitly null. Without this flag
            // Windows can copy the parent's redirected std handles separately.
            dwFlags: STARTF_USESTDHANDLES,
            ..Default::default()
        };
        let mut child = PROCESS_INFORMATION::default();
        // SAFETY: all inputs remain live until CreateProcessW returns and
        // outputs point to initialized storage. Null env and cwd inherit the
        // developer's context; bInheritHandles=FALSE excludes all handles.
        let mut spawn = |flags| {
            let mut writable = args.clone();
            let ok = unsafe {
                CreateProcessW(
                    exe.as_ptr(),
                    writable.as_mut_ptr(),
                    null(),
                    null(),
                    0,
                    flags | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
                    null(),
                    null(),
                    &startup,
                    &mut child,
                )
            };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        };
        // Keep an SSH or terminal owner's job from ending a detached
        // Workspace when local job policy permits independent processes.
        if let Err(error) = spawn(CREATE_BREAKAWAY_FROM_JOB) {
            if error.raw_os_error() != Some(ERROR_ACCESS_DENIED as i32) {
                return Err(error);
            }
            spawn(0)?;
        }
        // SAFETY: successful creation transfers these two handles to the caller.
        let process = unsafe { OwnedHandle::from_raw_handle(child.hProcess) };
        drop(unsafe { OwnedHandle::from_raw_handle(child.hThread) });
        Ok(Self {
            process,
            id: child.dwProcessId,
        })
    }

    /// Qualify the claimed pipe against the process launched by this invocation.
    pub fn id(&self) -> u32 {
        self.id
    }

    pub(super) fn wait_for_exit(&self, timeout: std::time::Duration) -> io::Result<Option<u32>> {
        // SAFETY: this owned process handle supports SYNCHRONIZE. A signaled
        // kernel process object has terminated and its exit status is final.
        let status = unsafe {
            WaitForSingleObject(
                self.process.as_raw_handle(),
                timeout.as_millis().min(u32::MAX as u128 - 1) as u32,
            )
        };
        match status {
            WAIT_TIMEOUT => return Ok(None),
            WAIT_OBJECT_0 => (),
            _ => return Err(io::Error::last_os_error()),
        }
        let mut code = 0;
        // SAFETY: the handle was returned by CreateProcessW and the output is local.
        if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(code))
    }

    /// Clean up only this unqualified candidate after failed startup.
    pub fn stop(&self) {
        // SAFETY: the original process handle stays owned through both calls.
        unsafe {
            if TerminateProcess(self.process.as_raw_handle(), 1) != 0 {
                WaitForSingleObject(self.process.as_raw_handle(), 5000);
            }
        }
    }
}
