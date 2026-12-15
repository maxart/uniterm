//! The native Windows console uses the same emulator and damage renderer as
//! Unix. Keep terminal state and render buffers per attachment across writes.
use crate::{Renderer, Terminal};

#[derive(Default)]
pub(super) struct Screen {
    renderer: Renderer,
    modes: Option<(bool, bool, bool)>,
    bytes: Vec<u8>,
}

impl Screen {
    pub(super) fn render(&mut self, terminal: &Terminal, full: bool) -> &mut Vec<u8> {
        self.bytes.clear();
        if full {
            self.renderer.render_full(terminal.grid(), &mut self.bytes);
        } else {
            self.renderer
                .render_pane_damage_with_scroll(terminal.grid(), 0, 0, &mut self.bytes);
        }
        let (x, y) = terminal.cursor();
        self.renderer.place_cursor(x, y, &mut self.bytes);
        let modes = (
            terminal.cursor_visible(),
            terminal.bracketed_paste(),
            terminal.app_cursor(),
        );
        if full || self.modes != Some(modes) {
            self.bytes
                .extend_from_slice(if modes.0 { b"\x1b[?25h" } else { b"\x1b[?25l" });
            self.bytes.extend_from_slice(if modes.1 {
                b"\x1b[?2004h"
            } else {
                b"\x1b[?2004l"
            });
            self.bytes
                .extend_from_slice(if modes.2 { b"\x1b[?1h" } else { b"\x1b[?1l" });
            self.modes = Some(modes);
        }
        &mut self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_console_redraws_first_attach_and_keeps_idle_silent() {
        let mut terminal = Terminal::new(120, 40);
        let mut screen = Screen::default();
        let mut view = Terminal::new(120, 40);
        view.feed(screen.render(&terminal, true));
        terminal.grid_mut().clear_damage();
        assert!(screen.render(&terminal, false).is_empty());
        terminal.feed("agent: 界".as_bytes());
        let damage = screen.render(&terminal, false);
        assert!(damage.len() < 80);
        view.feed(damage);
        assert_eq!(view.dump_text(), terminal.dump_text());
        assert_eq!(view.cursor(), terminal.cursor());
        terminal.grid_mut().clear_damage();
        let mut second = Screen::default();
        let mut reattached = Terminal::new(120, 40);
        reattached.feed(second.render(&terminal, true));
        assert_eq!(reattached.dump_text(), view.dump_text());
        assert!(screen.render(&terminal, false).is_empty());
        assert!(second.render(&terminal, false).is_empty());
    }
}
