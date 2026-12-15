//! Unix socket admission for the attach and control listeners.

use std::io;
use std::os::fd::{AsFd, AsRawFd};

/// At a fixed limit an unused maintenance connection must return the slot so
/// another operator can finish a request. Ordinary connections have no timer.
pub(crate) const FIRST_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// XNU can dequeue and close the peer before returning EMFILE. Probe first so
/// the pending request survives while the caller grows or releases a slot.
pub(crate) fn accept<T>(
    listener: &impl AsFd,
    syscall: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let attempt = || {
        #[cfg(target_os = "macos")]
        drop(listener.as_fd().try_clone_to_owned()?);
        syscall()
    };
    match attempt() {
        Err(error) if error.raw_os_error() == Some(libc::EMFILE) => {
            // Cached readiness can outlive the last pending connection. A full
            // table can mask EAGAIN; an empty queue must still go back to sleep.
            let mut state = libc::pollfd {
                fd: listener.as_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: state holds one valid pollfd, and the zero timeout only
            // examines the current kernel readiness for this borrowed listener.
            if unsafe { libc::poll(&mut state, 1, 0) } == 0 {
                Err(io::ErrorKind::WouldBlock.into())
            } else {
                Err(error)
            }
        }
        result => result,
    }
}
