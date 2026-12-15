//! Bounded nonblocking client writes and coalescing of partial render frames.

use super::*;

impl Client {
    // A broadcast can discover a dead peer outside its own readiness callback.
    // The loop reaps it before polling again, even if its read side stays open.
    pub(super) fn disconnect(&mut self) {
        self.dead = true;
        self.viewport_delivery = ViewportDelivery::Ready;
        self.outbuf.clear();
        self.out_offset = 0;
        self.render_end = None;
    }

    pub(super) fn queue(&mut self, bytes: &[u8]) {
        if self.dead {
            return;
        }
        let pending = self.outbuf.len().saturating_sub(self.out_offset);
        if pending.saturating_add(bytes.len()) > MAX_PENDING_CLIENT {
            self.disconnect();
            let _ = self.stream.shutdown(Shutdown::Both);
            return;
        }
        if self.out_offset != 0 {
            let drained = self.out_offset;
            self.outbuf.drain(..drained);
            self.render_end = self
                .render_end
                .and_then(|end| end.checked_sub(drained))
                .filter(|end| *end != 0);
            self.out_offset = 0;
        }
        self.outbuf.extend_from_slice(bytes);
    }

    /// A blocked client already needs a fresh baseline when the partial
    /// frame drains. Skip diffing and encoding superseded output entirely.
    pub(super) fn begin_damage(&mut self) -> Option<Vec<u8>> {
        if self.dead || self.repaint_pending {
            return None;
        }
        if self.render_end.is_some() {
            self.repaint_pending = true;
            return None;
        }
        Some(std::mem::take(&mut self.render_ops))
    }

    pub(super) fn finish_damage(&mut self, reg: &Registry, token: Token, ops: Vec<u8>) {
        if ops.is_empty() {
            self.render_ops = ops;
            return;
        }
        let message = ServerMessage::RenderOps(ops);
        let mut frame = std::mem::take(&mut self.render_frame);
        uniterm_proto::encode_frame_into(&message, &mut frame);
        self.queue_render(&frame);
        self.flush();
        let _ = set_interest(reg, self, token);
        // A large initial image must not pin its peak allocation per client.
        const KEEP: usize = 64 * 1024;
        if frame.capacity() <= KEEP {
            frame.clear();
            self.render_frame = frame;
        }
        if let ServerMessage::RenderOps(mut bytes) = message {
            if bytes.capacity() <= KEEP {
                bytes.clear();
                self.render_ops = bytes;
            }
        }
    }

    /// Queue terminal render output without allowing repaint bursts to evict a
    /// healthy but temporarily backpressured client.
    ///
    /// An incomplete frame already on the stream cannot be removed. Later
    /// render frames are therefore collapsed into one full repaint after that
    /// frame drains. Non-render protocol replies still use [`Self::queue`] and
    /// retain the hard memory bound.
    pub(super) fn queue_render(&mut self, bytes: &[u8]) {
        if self.dead {
            return;
        }
        if self.render_end.is_some() {
            self.repaint_pending = true;
            return;
        }
        self.queue(bytes);
        if !self.dead {
            self.render_end = Some(self.outbuf.len());
        }
    }

    pub(super) fn flush(&mut self) {
        // Once render output has been superseded, only an actual writable
        // readiness event may drain the older partial frame. This guarantees
        // the event handler observes the empty transition and schedules the
        // authoritative repaint instead of silently clearing the queue from an
        // unrelated broadcast.
        if self.repaint_pending || self.viewport_delivery == ViewportDelivery::Stalled {
            return;
        }
        self.flush_ready();
    }

    pub(super) fn flush_ready(&mut self) {
        // mio readiness is edge-triggered on supported Unix pollers. Drain
        // until the socket reports real backpressure; voluntarily stopping at
        // a byte budget can leave an incomplete protocol frame with no future
        // writable edge to finish it.
        while self.out_offset < self.outbuf.len() {
            match self
                .stream
                .write(&self.session.outbuf[self.session.out_offset..])
            {
                Ok(0) => {
                    self.disconnect();
                    return;
                }
                Ok(n) => {
                    self.viewport_delivery = ViewportDelivery::Ready;
                    self.out_offset += n;
                    if self
                        .render_end
                        .is_some_and(|render_end| self.out_offset >= render_end)
                    {
                        self.render_end = None;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if self.viewport_delivery == ViewportDelivery::Ready {
                        self.viewport_delivery = ViewportDelivery::Waiting(
                            std::time::Instant::now() + VIEWPORT_WRITE_TIMEOUT,
                        );
                    }
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.disconnect();
                    return;
                }
            }
        }
        if self.out_offset == self.outbuf.len() {
            self.outbuf.clear();
            self.out_offset = 0;
            self.render_end = None;
        }
    }
    pub(super) fn wants_write(&self) -> bool {
        !self.dead && self.out_offset < self.outbuf.len()
    }
}
