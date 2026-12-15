//! Dismiss a transient notification in place, even across a split.
//! Its rectangle lies entirely inside the content area, between the rails.

use super::*;

fn overlap(a: Rect, b: Rect) -> Option<Rect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let w = a.right().min(b.right()).saturating_sub(x);
    let h = a.bottom().min(b.bottom()).saturating_sub(y);
    (w != 0 && h != 0).then(|| Rect::new(x, y, w, h))
}

impl Server {
    pub(super) fn expire_notification(&mut self, reg: &Registry) {
        let covered = self.notification_rect();
        self.notification = None;
        let Some(covered) = covered else {
            return;
        };
        let mut ops = Vec::new();
        if let Some(view) = &self.today {
            Renderer::new().restore_region(&view.grid, self.chrome_area().0, covered, &mut ops);
        } else {
            for &(id, rect) in &self.current_layout.panes {
                let Some(region) = overlap(rect, covered) else {
                    continue;
                };
                let Some(pane) = self.panes.get(&id) else {
                    continue;
                };
                if let Some(copy) = &pane.copy {
                    // Frozen scrollback has its own selection and indicator.
                    copy.render(pane.term.grid(), rect, &mut ops);
                } else {
                    Renderer::new().restore_region(pane.term.grid(), rect, region, &mut ops);
                }
            }
            let mut clipped = Layout::default();
            for divider in &self.current_layout.dividers {
                if let Some(rect) = overlap(divider.rect, covered) {
                    clipped.dividers.push(uniterm_core::layout::Divider {
                        dir: divider.dir,
                        rect,
                    });
                }
            }
            chrome_ui::draw_dividers(&clipped, self.config.theme.divider, &mut ops);
        }
        if let Some(menu) = &self.context_menu {
            menu.render(&self.config.theme, self.cols, self.rows, &mut ops);
        }
        self.append_cursor(&mut ops);
        let frame = encode_frame(&ServerMessage::RenderOps(ops));
        for (token, client) in &mut self.clients {
            if !client.attached || client.dead || client.overlay || client.direct.is_some() {
                continue;
            }
            client.renderer.invalidate();
            client.queue_render(&frame);
            client.flush();
            let _ = set_interest(reg, client, *token);
        }
    }
}
