//! Terminal feedback for one blocking update phase. Dropping the phase stops
//! its ticker before the next message or confirmation reads the terminal.

use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

static DETACHED: AtomicBool = AtomicBool::new(false);

pub(super) fn detached_worker() {
    DETACHED.store(true, Ordering::Relaxed);
}

fn reader_present() -> bool {
    if !DETACHED.load(Ordering::Relaxed) {
        return true;
    }
    // The foreground process holds the read end of the worker's result pipe.
    // Poll only during an explicit update, without blocking or consuming data.
    let mut fd = libc::pollfd {
        fd: libc::STDOUT_FILENO,
        events: 0,
        revents: 0,
    };
    let status = unsafe { libc::poll(&mut fd, 1, 0) };
    status >= 0 && fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) == 0
}

#[derive(Default)]
pub(super) struct Progress {
    ticker: Option<(mpsc::Sender<()>, thread::JoinHandle<()>)>,
}

impl Progress {
    pub(super) fn start(enabled: bool, label: &str) -> Self {
        if !enabled || !reader_present() {
            return Self::default();
        }
        let mut err = io::stderr().lock();
        if !io::stderr().is_terminal()
            || std::env::var_os("TERM").is_some_and(|term| term == "dumb")
        {
            let _ = writeln!(err, "{label}...");
            return Self::default();
        }
        // In the detached worker, only its main thread should receive the
        // termination signals it defers while restoring Overwatch.
        let Ok(mask) = super::live_server::RestoreSignals::defer() else {
            let _ = writeln!(err, "{label}...");
            return Self::default();
        };
        let _ = write!(err, "{label}... |");
        let _ = err.flush();
        drop(err);
        let (stop, events) = mpsc::channel();
        let ticker = thread::Builder::new()
            .name("update-progress".into())
            .spawn(move || {
                for frame in [b'/', b'-', b'\\', b'|'].into_iter().cycle() {
                    if events.recv_timeout(Duration::from_millis(150))
                        != Err(RecvTimeoutError::Timeout)
                    {
                        break;
                    }
                    if !reader_present() {
                        break;
                    }
                    let mut err = io::stderr().lock();
                    if err
                        .write_all(&[8, frame])
                        .and_then(|_| err.flush())
                        .is_err()
                    {
                        break;
                    }
                }
            });
        drop(mask);
        match ticker {
            Ok(ticker) => Self {
                ticker: Some((stop, ticker)),
            },
            Err(_) => {
                let _ = io::stderr().write_all(b"\x08 \x08\n");
                Self::default()
            }
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if let Some((stop, ticker)) = self.ticker.take() {
            drop(stop);
            let _ = ticker.join();
            if reader_present() {
                let _ = io::stderr().write_all(b"\x08 \x08\n");
            }
        }
    }
}
