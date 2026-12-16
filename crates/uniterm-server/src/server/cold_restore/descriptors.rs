//! Descriptor admission and pressure accounting for recovery and interactive launches.
use super::{ColdRestoreQueue, PaneId, Server};

/// Descriptors one live Pane can hold at once: its PTY master, its shell exit
/// watch and its foreground watch. Matches the handoff reservation.
pub(super) const DESCRIPTORS_PER_PANE: usize = 3;

/// Headroom background restore leaves for listeners, attached and control
/// clients, the runtime, watchers, persistence writes and the short-lived
/// descriptors of a spawn (the PTY slave, the exec status pipe). Equal to the
/// handoff reservation, so a fully reserved restore admits its last Pane.
pub(super) const BACKGROUND_DESCRIPTOR_RESERVE: usize = 64;

/// Smaller floor for a Pane the user asked for directly. Even an explicit
/// promotion may not consume the descriptors a checkpoint write needs.
pub(super) const INTERACTIVE_DESCRIPTOR_RESERVE: usize = 32;

/// Who is asking for a restore PTY, which decides how much headroom remains.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::server) enum RestoreDemand {
    /// Off-screen Panes drained by the bounded background step.
    Background,
    /// A visible, focused, typed-into or explicitly retried Pane.
    Interactive,
}

/// The soft descriptor limit this process may reach. An unreadable or
/// unlimited value imposes no budget; a real shortage is still non-fatal.
pub(super) fn descriptor_soft_limit() -> libc::rlim_t {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes only the valid, initialized struct passed here.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return libc::RLIM_INFINITY;
    }
    limit.rlim_cur
}

/// A process, PTY or file-table limit may prevent a valid launch temporarily.
fn descriptor_exhausted(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOSPC | libc::EAGAIN)
    )
}

/// A refusal by the descriptor budget, before any allocation was attempted.
/// It travels inside the `io::Error` so callers recognize it without text.
#[derive(Debug)]
struct DescriptorShortage(libc::rlim_t);

impl std::fmt::Display for DescriptorShortage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "No free file descriptors for this Pane (limit {}).",
            self.0
        )
    }
}

impl std::error::Error for DescriptorShortage {}

/// Whether a Pane lacks a PTY only because descriptors ran out, by the budget
/// or in the kernel. Such a Pane waits for capacity; nothing is wrong with
/// its directory or command.
pub(in crate::server) fn is_descriptor_shortage(error: &std::io::Error) -> bool {
    descriptor_exhausted(error)
        || error
            .get_ref()
            .is_some_and(|inner| inner.is::<DescriptorShortage>())
}

impl ColdRestoreQueue {
    fn descriptor_limit(&self) -> libc::rlim_t {
        if let Some(limit) = self.descriptor_limit.get() {
            return limit;
        }
        let limit = descriptor_soft_limit();
        self.descriptor_limit.set(Some(limit));
        limit
    }
}
impl Server {
    /// Raise the soft descriptor limit toward what `panes` saved Panes need,
    /// with the same reservation a live handoff uses, then fix the budget the
    /// restore is measured against. Called once per restore, never on a timer.
    pub(in crate::server) fn preflight_restore_descriptors(&mut self, panes: usize) {
        // A refused increase is not an error: the budget below reflects the
        // limit actually in force and excess Panes simply wait.
        // Panes being retired still hold descriptors until the kernel reports
        // their exit, so they are reserved alongside the saved ones.
        let panes = panes.saturating_add(self.retiring_ptys.len());
        let _ = crate::server::handoff::reserve_descriptors(panes, self.clients.len());
        let limit = descriptor_soft_limit();
        self.cold_restore.descriptor_limit.set(Some(limit));
    }

    /// Descriptors the core loop's own Panes and clients can hold right now,
    /// derived from the owning maps in constant time rather than by asking
    /// the kernel. A live Pane is charged its full allowance up front.
    pub(in crate::server) fn descriptor_usage(&self) -> usize {
        self.pane_tokens
            .len()
            .saturating_mul(DESCRIPTORS_PER_PANE)
            .saturating_add(self.retiring_ptys.len().saturating_mul(2))
            .saturating_add(self.clients.len())
    }

    /// Whether one more restored Pane fits under the soft limit while leaving
    /// the reserve that `demand` must not touch.
    pub(in crate::server) fn descriptor_headroom(&self, demand: RestoreDemand) -> bool {
        let reserve = match demand {
            RestoreDemand::Background => BACKGROUND_DESCRIPTOR_RESERVE,
            RestoreDemand::Interactive => INTERACTIVE_DESCRIPTOR_RESERVE,
        };
        let needed = self
            .descriptor_usage()
            .saturating_add(DESCRIPTORS_PER_PANE)
            .saturating_add(reserve);
        let needed = needed as libc::rlim_t;
        needed <= self.cold_restore.descriptor_limit()
    }

    /// Headroom for work nobody is waiting on at the keyboard. After a real
    /// shortage it also requires that this server released something since,
    /// so automatic restore never retries into the same exhausted table.
    pub(super) fn restore_capacity_available(&self, demand: RestoreDemand) -> bool {
        let exhausted_at = self.cold_restore.exhausted_at;
        self.descriptor_headroom(demand)
            && exhausted_at.is_none_or(|at| self.descriptor_usage() < at)
    }

    /// Reserve enough descriptors for a requested launch and its control connections.
    pub(in crate::server) fn ensure_interactive_headroom(&mut self) -> bool {
        let estimated_room = self.descriptor_headroom(RestoreDemand::Interactive);
        let kernel_was_full = self
            .cold_restore
            .exhausted_at
            .is_some_and(|at| self.descriptor_usage() >= at);
        if estimated_room && !kernel_was_full {
            return true;
        }
        let grew = self.grow_descriptor_limit();
        // Other descriptors may have closed since the kernel refused. A
        // human retry can probe once even when policy forbids an increase.
        estimated_room || grew && self.descriptor_headroom(RestoreDemand::Interactive)
    }

    /// The reason shown in a Pane that was refused a PTY by the budget.
    pub(in crate::server) fn descriptor_shortage(&self) -> std::io::Error {
        std::io::Error::other(DescriptorShortage(self.cold_restore.descriptor_limit()))
    }

    /// Raise the soft limit for a Pane the user is asking for now, as far as
    /// the hard limit allows, and report whether it rose. Called only from an
    /// explicit creation, promotion or retry that found no room.
    pub(in crate::server) fn grow_descriptor_limit(&mut self) -> bool {
        let before = descriptor_soft_limit();
        if before == libc::RLIM_INFINITY {
            return false;
        }
        // Grow in steps of several Panes so a run of new Tabs costs one call.
        // Starting from the limit in force also covers descriptors the
        // estimate cannot see, which is what a real shortage means.
        let held = self
            .pane_tokens
            .len()
            .saturating_add(self.retiring_ptys.len());
        let covered = usize::try_from(before).unwrap_or(usize::MAX) / DESCRIPTORS_PER_PANE;
        let panes = held.max(covered).saturating_add(16);
        let _ = crate::server::handoff::reserve_descriptors(panes, self.clients.len());
        let after = descriptor_soft_limit();
        self.cold_restore.descriptor_limit.set(Some(after));
        if after <= before {
            return false;
        }
        // The table that was full is larger now.
        self.cold_restore.exhausted_at = None;
        true
    }

    /// Learn from a restore spawn. Success proves capacity returned; a real
    /// shortage records the usage at which the descriptor table was full.
    pub(in crate::server) fn note_restore_spawn(
        &mut self,
        pane: PaneId,
        result: &std::io::Result<()>,
    ) {
        match result {
            Ok(()) => {
                self.cold_restore.exhausted_at = None;
                self.cold_restore.capacity_blocked.retain(|id| *id != pane);
            }
            Err(error) if descriptor_exhausted(error) => {
                self.cold_restore.exhausted_at = Some(self.descriptor_usage());
                self.cold_restore.note_capacity_blocked(pane);
            }
            Err(_) => {}
        }
    }
}
