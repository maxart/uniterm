//! Live turn attention follows the agent across Tab moves and expires with its binding.
use super::*;

#[derive(Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
enum Turn {
    #[default]
    Tracking,
    // The agent status may still describe the preceding native session.
    NewSession,
    ReturnedToIdle,
    Finished,
    Interrupted,
}

/// The current response and the unread result are separate: starting another
/// turn does not acknowledge an earlier result.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Completion {
    turn: Turn,
    unseen: bool,
}

impl Completion {
    pub(super) fn new_session() -> Self {
        Self {
            turn: Turn::NewSession,
            unseen: false,
        }
    }

    fn is_unseen(&self) -> bool {
        self.unseen || self.turn == Turn::ReturnedToIdle
    }

    fn acknowledge(&mut self) -> bool {
        let changed = self.is_unseen();
        if self.turn == Turn::ReturnedToIdle {
            // A later provider receipt for this turn must not light it again.
            self.turn = Turn::Finished;
        }
        self.unseen = false;
        changed
    }

    pub(super) fn prompt(&mut self) {
        self.unseen = self.is_unseen();
        self.turn = Turn::Tracking;
    }

    fn status(&mut self, previous: AgentStatus, status: AgentStatus) {
        let was_busy = matches!(previous, AgentStatus::Working | AgentStatus::Tool);
        if matches!(status, AgentStatus::Working | AgentStatus::Tool) {
            if !was_busy || self.turn == Turn::NewSession {
                self.prompt();
            }
        } else if status == AgentStatus::Idle && was_busy && self.turn == Turn::Tracking {
            self.turn = Turn::ReturnedToIdle;
        }
    }

    pub(super) fn finish(&mut self) -> bool {
        if self.turn == Turn::Finished {
            return false;
        }
        let changed = !self.is_unseen();
        self.turn = Turn::Finished;
        self.unseen = true;
        changed
    }

    pub(super) fn interrupt(&mut self) -> bool {
        let changed = self.turn == Turn::ReturnedToIdle && !self.unseen;
        self.turn = Turn::Interrupted;
        changed
    }
}

impl PaneAgent {
    pub(super) fn attention(&self) -> projects::AgentAttention {
        projects::AgentAttention {
            waiting: u32::from(self.status.needs_human()),
            completed: self.completion.is_unseen(),
        }
    }

    /// Only changes to visible signals invalidate the cached marker projection.
    pub(super) fn set_status(&mut self, status: AgentStatus) -> bool {
        let before = self.attention();
        self.completion.status(self.status, status);
        self.status = status;
        self.attention() != before
    }
}

impl Server {
    /// Called when a frame displays live terminals. A covered or background
    /// Workspace can change selection without anyone seeing the selected Tab.
    pub(super) fn acknowledge_visible_completions(&mut self) -> bool {
        if self.today.is_some()
            || self.overview.is_some()
            || self.context_menu.is_some()
            || !self.clients.values().any(|c| {
                c.attached
                    && !c.dead
                    && !c.direct_only
                    && c.direct.is_none()
                    && !c.overlay
                    && !c.terminal_unfocused
                    && c.viewport_delivery != ViewportDelivery::Stalled
            })
        {
            return false;
        }
        let mut changed = false;
        for (pane, rect) in &self.current_layout.panes {
            if rect.w == 0 || rect.h == 0 {
                continue;
            }
            if let Some(agent) = self
                .panes
                .get_mut(pane)
                .filter(|pane| pane.copy.is_none())
                .and_then(|pane| pane.agent.as_mut())
            {
                changed |= agent.completion.acknowledge();
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_completed_turn_sets_an_unseen_marker() {
        use AgentStatus::{Idle, Permission, Starting, Tool, Working};
        let mut marker = Completion::default();
        marker.status(Starting, Idle);
        assert!(!marker.is_unseen());
        marker.status(Idle, Tool);
        marker.interrupt();
        marker.status(Tool, Idle);
        assert!(!marker.is_unseen());
        marker.status(Idle, Working);
        marker.status(Working, Permission);
        marker.status(Permission, Idle);
        assert!(!marker.is_unseen());

        marker.status(Working, Idle);
        assert!(marker.acknowledge());
        assert!(
            !marker.finish(),
            "late receipt for the same viewed response"
        );
        marker.prompt();
        assert!(
            marker.finish(),
            "a fast turn may finish before Working is sampled"
        );
        assert!(marker.acknowledge());
        marker.status(Working, Idle);
        assert!(!marker.is_unseen());
    }

    #[test]
    fn replacing_the_session_and_late_interrupts_do_not_leak_attention() {
        use AgentStatus::{Idle, Working};
        let mut marker = Completion::new_session();
        marker.status(Working, Idle);
        assert!(
            !marker.is_unseen(),
            "the preceding session supplied Working"
        );
        marker.status(Idle, Working);
        marker.status(Working, Idle);
        assert!(
            marker.interrupt(),
            "the provider corrected an inferred completion"
        );
        assert!(!marker.is_unseen());

        marker.prompt();
        marker.finish();
        marker.status(Idle, Working);
        marker.status(Working, Idle);
        marker.interrupt();
        assert!(
            marker.is_unseen(),
            "an older unread response is still available"
        );
        assert!(marker.acknowledge());
    }
}
