//! The client half of "Move to...": one numbered offer request at a time,
//! sent only to a host known to understand it.
//!
//! A protocol-37 server from before this feature cannot decode the request
//! and would close the attachment. Such a server still answers the Settings
//! request, without the extension a current server appends, so that existing
//! exchange is the capability check and an older host only ever sees a
//! request it already knew.

use crate::menu::MenuState;
use uniterm_proto::{encode_frame, ClientMessage};

const UNSUPPORTED: &str = "This host's Uniterm is older and cannot move tabs between Projects";

#[derive(Default)]
pub(crate) struct TabMove {
    /// Whether this connection's server advertised the current generation.
    capable: Option<bool>,
    /// The newest request; the only one whose offer may fill a picker.
    request: u64,
    /// A choice waiting for the capability answer: was it a context menu?
    awaiting: Option<bool>,
}

impl TabMove {
    /// "Move to..." was chosen. Returns the surface to show at once.
    pub(crate) fn ask(&mut self, clicked: bool, out: &mut Vec<u8>) -> MenuState {
        self.request += 1;
        self.awaiting = None;
        match self.capable {
            Some(true) => self.send(clicked, out),
            Some(false) => return MenuState::tab_destinations(None, &[], Some(UNSUPPORTED.into())),
            None => {
                self.awaiting = Some(clicked);
                out.extend(encode_frame(&ClientMessage::Settings));
            }
        }
        MenuState::tab_destinations_pending(self.request)
    }

    /// A Settings snapshot arrived; `advertised` is whether it carried the
    /// current generation's extension. Returns true when `menu` was replaced.
    pub(crate) fn capability(
        &mut self,
        advertised: bool,
        menu: &mut Option<MenuState>,
        out: &mut Vec<u8>,
    ) -> bool {
        self.capable = Some(advertised);
        let Some(clicked) = self.awaiting.take() else {
            return false;
        };
        // A picker dismissed or replaced while waiting asks for nothing.
        if menu.as_ref().and_then(MenuState::tab_move_pending) != Some(self.request) {
            return false;
        }
        if advertised {
            self.send(clicked, out);
            return false;
        }
        *menu = Some(MenuState::tab_destinations(
            None,
            &[],
            Some(UNSUPPORTED.into()),
        ));
        true
    }

    fn send(&self, clicked: bool, out: &mut Vec<u8>) {
        out.extend(encode_frame(&ClientMessage::TabMoveTargets {
            clicked,
            request: self.request,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uniterm_proto::FrameDecoder;

    fn frames(out: &[u8]) -> Vec<ClientMessage> {
        let mut decoder = FrameDecoder::new();
        decoder.push(out);
        std::iter::from_fn(|| decoder.decode_client().unwrap()).collect()
    }

    #[test]
    fn an_older_host_is_never_sent_the_new_request() {
        let mut state = TabMove::default();
        let mut out = Vec::new();
        let mut menu = Some(state.ask(true, &mut out));
        // Only the request every protocol-37 server answers went out.
        assert!(matches!(frames(&out)[..], [ClientMessage::Settings]));
        assert_eq!(menu.as_ref().unwrap().tab_move_pending(), Some(1));
        out.clear();
        // Its snapshot has no extension: the picker explains, nothing is sent.
        assert!(state.capability(false, &mut menu, &mut out));
        assert!(out.is_empty());
        assert_eq!(menu.as_ref().unwrap().tab_move_pending(), None);
        // Later choices on this connection do not ask the host at all.
        let again = state.ask(false, &mut out);
        assert!(out.is_empty());
        assert_eq!(again.tab_move_pending(), None);
    }

    #[test]
    fn a_current_host_gets_one_numbered_request_per_live_picker() {
        let mut state = TabMove::default();
        let mut out = Vec::new();
        let mut menu = Some(state.ask(true, &mut out));
        out.clear();
        assert!(!state.capability(true, &mut menu, &mut out));
        assert!(matches!(
            frames(&out)[..],
            [ClientMessage::TabMoveTargets {
                clicked: true,
                request: 1
            }]
        ));
        // Once known, the request goes out directly with a new number.
        out.clear();
        let next = state.ask(false, &mut out);
        assert!(matches!(
            frames(&out)[..],
            [ClientMessage::TabMoveTargets {
                clicked: false,
                request: 2
            }]
        ));
        assert_eq!(next.tab_move_pending(), Some(2));
        // An unrelated later snapshot sends nothing more.
        out.clear();
        assert!(!state.capability(true, &mut Some(next), &mut out));
        assert!(out.is_empty());
    }

    #[test]
    fn a_picker_dismissed_while_waiting_sends_nothing() {
        let mut state = TabMove::default();
        let mut out = Vec::new();
        let _dismissed = state.ask(true, &mut out);
        out.clear();
        let mut menu = None;
        assert!(!state.capability(true, &mut menu, &mut out));
        assert!(out.is_empty() && menu.is_none());
        // Dismissed and asked again: only the second, newer picker is served.
        let mut state = TabMove::default();
        let _first = state.ask(true, &mut out);
        let mut menu = Some(state.ask(false, &mut out));
        out.clear();
        state.capability(true, &mut menu, &mut out);
        assert!(matches!(
            frames(&out)[..],
            [ClientMessage::TabMoveTargets {
                clicked: false,
                request: 2
            }]
        ));
    }
}
