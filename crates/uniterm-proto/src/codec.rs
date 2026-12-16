//! Length-prefixed attach frames and backwards-compatible message extensions.

use crate::{ChromeMenu, ClientMessage, ServerMessage};
use serde::{de::DeserializeOwned, Serialize};

/// Cap for trusted server replies, including full terminal repaints.
pub const MAX_SERVER_FRAME: u32 = 8 * 1024 * 1024;

/// Tighter cap for untrusted client control frames received by the server.
/// This still admits the tested 1 MiB paste path while bounding imports and abuse.
pub const MAX_CLIENT_FRAME: u32 = 2 * 1024 * 1024;

/// Encode a message as a length-prefixed frame: `[len: u32 big-endian][payload]`.
pub fn encode_frame<M: Serialize>(msg: &M) -> Vec<u8> {
    let mut out = Vec::new();
    encode_frame_into(msg, &mut out);
    out
}

/// Append a frame without allocating an intermediate payload. Callers sending
/// repeated updates can clear and reuse the same buffer between writes.
pub fn encode_frame_into<M: Serialize>(msg: &M, out: &mut Vec<u8>) {
    let start = out.len();
    out.extend_from_slice(&[0; 4]);
    bincode::serialize_into(&mut *out, msg).expect("serialize message");
    let len = u32::try_from(out.len() - start - 4).expect("frame length exceeds u32");
    out[start..start + 4].copy_from_slice(&len.to_be_bytes());
}

/// Accumulates bytes from chunked socket reads and yields whole messages.
///
/// mio hands us arbitrary-sized reads, so a message may arrive split across
/// several reads or several messages in one read. This buffers until a full
/// frame is present, then decodes it.
pub struct FrameDecoder {
    buf: Vec<u8>,
    offset: usize,
    max_frame: u32,
    failed: Option<FrameError>,
}

impl Default for FrameDecoder {
    fn default() -> Self {
        Self {
            buf: Vec::new(),
            offset: 0,
            max_frame: MAX_SERVER_FRAME,
            failed: None,
        }
    }
}

impl FrameDecoder {
    pub fn new() -> Self {
        FrameDecoder::default()
    }

    /// Construct a decoder with a direction-specific payload limit.
    pub fn with_max_frame(max_frame: u32) -> Self {
        Self {
            max_frame: max_frame.max(1),
            ..Self::default()
        }
    }

    /// Append freshly read bytes without ever growing beyond the configured cap.
    /// A limit violation is remembered and returned by the next [`Self::decode`].
    pub fn push(&mut self, data: &[u8]) {
        if self.failed.is_some() {
            return;
        }
        if self.offset != 0 {
            self.buf.drain(..self.offset);
            self.offset = 0;
        }
        let max_buffer = self.max_frame as usize + 4;
        let Some(new_len) = self.buf.len().checked_add(data.len()) else {
            self.failed = Some(FrameError::BufferOverflow(usize::MAX));
            return;
        };
        if new_len > max_buffer {
            self.failed = Some(FrameError::BufferOverflow(new_len));
            return;
        }
        self.buf.extend_from_slice(data);
        if self.buf.len() >= 4 {
            let len = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
            if len > self.max_frame {
                self.failed = Some(FrameError::Oversized(len));
            }
        }
    }

    /// Bytes still owned by a healthy decoder when transferring a connection.
    /// A connection with a fatal framing error must be retired by its owner.
    pub fn pending_bytes(&self) -> Result<&[u8], FrameError> {
        self.failed
            .map_or_else(|| Ok(&self.buf[self.offset..]), Err)
    }

    /// Decode the next complete message, if one is fully buffered.
    /// Returns `Err` only on a corrupt frame (oversized length or bad payload).
    pub fn decode<M: DeserializeOwned>(&mut self) -> Result<Option<M>, FrameError> {
        self.decode_payload(|payload| bincode::deserialize(payload))
    }

    /// Read optional suffixes after the complete original message, so older
    /// protocol-37 peers can skip them using the length prefix.
    pub fn decode_server(&mut self) -> Result<Option<ServerMessage>, FrameError> {
        self.decode_payload(|payload| {
            let mut message = bincode::deserialize(payload)?;
            if matches!(message, ServerMessage::MachineNavigation { local: false }) {
                let mut tail = message_extensions(payload, &message)?;
                if let Some(rail) = next_extension(&mut tail)? {
                    return Ok(ServerMessage::MachineRail(rail));
                }
            }
            if matches!(message, ServerMessage::Settings { .. }) {
                let mut tail = message_extensions(payload, &message)?;
                if let ServerMessage::Settings { settings, .. } = &mut message {
                    settings.tab_widths = next_extension(&mut tail)?;
                    settings.combined_projects = next_extension(&mut tail)?;
                    settings.can_move_tabs_between_projects =
                        next_extension(&mut tail)?.unwrap_or(false);
                    settings.can_clone_project = next_extension(&mut tail)?.unwrap_or(false);
                }
            } else if matches!(
                message,
                ServerMessage::OpenMenu {
                    menu: ChromeMenu::Tabs,
                    ..
                }
            ) {
                let mut tail = message_extensions(payload, &message)?;
                if let ServerMessage::OpenMenu { tab, .. } = &mut message {
                    *tab = next_extension(&mut tail)?.flatten();
                }
            }
            Ok(message)
        })
    }

    /// Decode Settings edits from either generation on the existing socket.
    pub fn decode_client(&mut self) -> Result<Option<ClientMessage>, FrameError> {
        self.decode_payload(|payload| {
            let mut message = bincode::deserialize(payload)?;
            if matches!(message, ClientMessage::SettingsApply(_)) {
                let mut tail = message_extensions(payload, &message)?;
                if let ClientMessage::SettingsApply(patch) = &mut message {
                    patch.tab_widths = next_extension(&mut tail)?.unwrap_or_default();
                    patch.combined_projects = next_extension(&mut tail)?.flatten();
                }
            }
            Ok(message)
        })
    }

    fn decode_payload<M>(
        &mut self,
        parse: impl FnOnce(&[u8]) -> bincode::Result<M>,
    ) -> Result<Option<M>, FrameError> {
        if let Some(error) = self.failed.take() {
            self.buf.clear();
            self.offset = 0;
            return Err(error);
        }
        let pending = &self.buf[self.offset..];
        if pending.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes([pending[0], pending[1], pending[2], pending[3]]);
        if len > self.max_frame {
            return Err(FrameError::Oversized(len));
        }
        let total = 4 + len as usize;
        if pending.len() < total {
            return Ok(None); // wait for more bytes
        }
        let msg = parse(&pending[4..total]).map_err(|_| FrameError::Corrupt)?;
        self.offset += total;
        if self.offset == self.buf.len() {
            self.buf.clear();
            self.offset = 0;
        }
        Ok(Some(msg))
    }
}

// Only extensible frames pay to locate their optional suffixes. Legacy peers read
// exactly the original payload and the frame length skips the extensions.
fn message_extensions<'a, M: Serialize>(
    payload: &'a [u8],
    message: &M,
) -> bincode::Result<&'a [u8]> {
    let size = bincode::serialized_size(message)? as usize;
    payload
        .get(size..)
        .ok_or_else(|| bincode::ErrorKind::Custom("invalid message extension offset".into()).into())
}

fn next_extension<T: DeserializeOwned>(tail: &mut &[u8]) -> bincode::Result<Option<T>> {
    if tail.is_empty() {
        Ok(None)
    } else {
        bincode::deserialize_from(tail).map(Some)
    }
}

/// A frame-decoding error. Both variants are fatal for the connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    Oversized(u32),
    BufferOverflow(usize),
    Corrupt,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reusable_encoder_appends_legacy_frames_without_reallocating() {
        let mut out = Vec::with_capacity(1024);
        let capacity = out.capacity();
        let mut expected = Vec::new();
        for msg in [ClientMessage::Detach, ClientMessage::Input(vec![42; 300])] {
            let payload = bincode::serialize(&msg).unwrap();
            let start = expected.len();
            expected.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            expected.extend_from_slice(&payload);
            assert_eq!(encode_frame(&msg), expected[start..]);
            encode_frame_into(&msg, &mut out);
            assert_eq!(out, expected);
            assert_eq!(out.capacity(), capacity);
        }
    }

    #[test]
    fn frame_round_trips() {
        let msg = ClientMessage::Input(b"hello".to_vec());
        let bytes = encode_frame(&msg);
        let mut dec = FrameDecoder::new();
        dec.push(&bytes);
        let out: ClientMessage = dec.decode().unwrap().unwrap();
        assert!(matches!(out, ClientMessage::Input(v) if v == b"hello"));
    }

    #[test]
    fn handles_split_reads() {
        // A frame arriving in two chunks must still decode.
        let bytes = encode_frame(&ClientMessage::Resize { cols: 80, rows: 24 });
        let (a, b) = bytes.split_at(3);
        let mut dec = FrameDecoder::new();
        dec.push(a);
        assert!(matches!(dec.decode::<ClientMessage>(), Ok(None)));
        dec.push(b);
        assert!(matches!(
            dec.decode::<ClientMessage>().unwrap().unwrap(),
            ClientMessage::Resize { cols: 80, rows: 24 }
        ));
    }

    #[test]
    fn handles_multiple_frames_in_one_push() {
        let mut buf = encode_frame(&ClientMessage::Detach);
        buf.extend(encode_frame(&ClientMessage::Input(b"x".to_vec())));
        let mut dec = FrameDecoder::new();
        dec.push(&buf);
        assert!(matches!(
            dec.decode::<ClientMessage>().unwrap().unwrap(),
            ClientMessage::Detach
        ));
        assert!(matches!(
            dec.decode::<ClientMessage>().unwrap().unwrap(),
            ClientMessage::Input(_)
        ));
        assert!(matches!(dec.decode::<ClientMessage>(), Ok(None)));
    }

    #[test]
    fn rejects_oversized_frame() {
        let mut dec = FrameDecoder::new();
        dec.push(&u32::to_be_bytes(MAX_SERVER_FRAME + 1));
        assert!(matches!(
            dec.decode::<ClientMessage>(),
            Err(FrameError::Oversized(_))
        ));
    }

    #[test]
    fn rejects_buffer_growth_before_appending_past_the_limit() {
        let mut dec = FrameDecoder::with_max_frame(8);
        dec.push(&8u32.to_be_bytes());
        dec.push(&[0; 9]);
        assert!(dec.buf.len() <= 4);
        assert!(matches!(
            dec.decode::<ClientMessage>(),
            Err(FrameError::BufferOverflow(13))
        ));
    }
}
