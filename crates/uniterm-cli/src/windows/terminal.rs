//! Console mode changes live only for the physical attachment. The keyboard
//! reader blocks on console records, including native window-size events.
use super::receive;
use std::io::{self, Write};
use uniterm_core::keyboard::KeyboardInput;
use uniterm_proto::{encode_frame, ClientMessage, ServerMessage};
use uniterm_server::windows::Pipe;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Console::*;

struct Mode {
    handle: HANDLE,
    previous: u32,
}

impl Mode {
    fn set(stream: STD_HANDLE, update: impl FnOnce(u32) -> u32) -> io::Result<Self> {
        // SAFETY: standard handles are borrowed for the life of the process,
        // and Win32 checks the handle and writes a single mode value.
        unsafe {
            let handle = GetStdHandle(stream);
            let mut previous = 0;
            if GetConsoleMode(handle, &mut previous) == 0
                || SetConsoleMode(handle, update(previous)) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle, previous })
        }
    }
}

impl Drop for Mode {
    fn drop(&mut self) {
        // SAFETY: this is the borrowed handle and original mode from set().
        unsafe {
            SetConsoleMode(self.handle, self.previous);
        }
    }
}

fn size() -> io::Result<(u16, u16)> {
    let mut screen = CONSOLE_SCREEN_BUFFER_INFO::default();
    // SAFETY: screen has space for the complete native structure.
    if unsafe { GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut screen) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        (i32::from(screen.srWindow.Right) - i32::from(screen.srWindow.Left) + 1).clamp(1, 32767)
            as u16,
        (i32::from(screen.srWindow.Bottom) - i32::from(screen.srWindow.Top) + 1).clamp(1, 32767)
            as u16,
    ))
}

struct Keys {
    prefix: bool,
    high_surrogate: Option<u16>,
    paste: KeyboardInput,
}

impl Keys {
    fn character(&mut self, unit: u16, output: &mut Vec<u8>) {
        let mut utf8 = [0; 4];
        if let Some(high) = self.high_surrogate.take() {
            if (0xdc00..=0xdfff).contains(&unit) {
                let scalar =
                    0x10000 + ((u32::from(high) - 0xd800) << 10) + (u32::from(unit) - 0xdc00);
                output.extend_from_slice(
                    char::from_u32(scalar)
                        .unwrap_or(char::REPLACEMENT_CHARACTER)
                        .encode_utf8(&mut utf8)
                        .as_bytes(),
                );
                return;
            }
            output.extend_from_slice(
                char::REPLACEMENT_CHARACTER
                    .encode_utf8(&mut utf8)
                    .as_bytes(),
            );
        }
        if (0xd800..=0xdbff).contains(&unit) {
            self.high_surrogate = Some(unit);
        } else {
            output.extend_from_slice(
                char::from_u32(u32::from(unit))
                    .unwrap_or(char::REPLACEMENT_CHARACTER)
                    .encode_utf8(&mut utf8)
                    .as_bytes(),
            );
        }
    }

    fn record(&mut self, key: KEY_EVENT_RECORD, output: &mut Vec<u8>) -> bool {
        // SAFETY: ReadConsoleInputW fills the UnicodeChar branch of this union.
        let unit = unsafe { key.uChar.UnicodeChar };
        // Console size records require ReadConsoleInputW. In VT input mode
        // translated cursor/function keys arrive as ESC sequence characters.
        // Alt+Numpad and IME Unicode packets may deliver text on key-up.
        // Ordinary key-up records duplicate the corresponding key press.
        if key.bKeyDown == 0 && !matches!(key.wVirtualKeyCode, 0x12 | 0xe7 | 0) {
            return false;
        }
        if unit == 0 {
            return false;
        }
        for _ in 0..key.wRepeatCount {
            let in_paste = u8::try_from(unit).is_ok_and(|b| self.paste.observe_byte(b));
            if !in_paste {
                if self.prefix {
                    self.prefix = false;
                    if unit == u16::from(b'd') {
                        return true;
                    }
                    output.push(1);
                    if unit == 1 {
                        continue;
                    }
                } else if unit == 1 {
                    self.prefix = true;
                    continue;
                }
            }
            self.character(unit, output);
        }
        false
    }
}

fn keyboard(pipe: &mut Pipe, mut dimensions: (u16, u16)) -> io::Result<()> {
    let mut records = [INPUT_RECORD::default(); 64];
    let mut bytes = Vec::with_capacity(256);
    let mut keys = Keys {
        prefix: false,
        high_surrogate: None,
        paste: KeyboardInput::default(),
    };
    loop {
        let mut count = 0;
        // SAFETY: records holds exactly the number of writable records passed.
        if unsafe {
            ReadConsoleInputW(
                GetStdHandle(STD_INPUT_HANDLE),
                records.as_mut_ptr(),
                records.len() as u32,
                &mut count,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        for record in &records[..count as usize] {
            match u32::from(record.EventType) {
                KEY_EVENT => {
                    // SAFETY: EventType identifies the active union branch.
                    if keys.record(unsafe { record.Event.KeyEvent }, &mut bytes) {
                        send_bytes(pipe, &mut bytes)?;
                        return Ok(());
                    }
                }
                WINDOW_BUFFER_SIZE_EVENT => {
                    send_bytes(pipe, &mut bytes)?;
                    let next = size()?;
                    if next != dimensions {
                        dimensions = next;
                        pipe.write_all(&encode_frame(&ClientMessage::Resize {
                            cols: next.0,
                            rows: next.1,
                        }))?;
                    }
                }
                _ => {}
            }
        }
        send_bytes(pipe, &mut bytes)?;
    }
}

fn send_bytes(pipe: &mut Pipe, bytes: &mut Vec<u8>) -> io::Result<()> {
    if !bytes.is_empty() {
        let message = ClientMessage::Input(std::mem::take(bytes));
        pipe.write_all(&encode_frame(&message))?;
        if let ClientMessage::Input(mut used) = message {
            used.clear();
            *bytes = used;
        }
    }
    Ok(())
}

pub(super) fn attach(mut pipe: Pipe) -> io::Result<()> {
    let _output = Mode::set(STD_OUTPUT_HANDLE, |mode| {
        mode | ENABLE_PROCESSED_OUTPUT
            | ENABLE_VIRTUAL_TERMINAL_PROCESSING
            | DISABLE_NEWLINE_AUTO_RETURN
    })?;
    let _input = Mode::set(STD_INPUT_HANDLE, |mode| {
        (mode
            & !(ENABLE_LINE_INPUT
                | ENABLE_ECHO_INPUT
                | ENABLE_PROCESSED_INPUT
                | ENABLE_QUICK_EDIT_MODE))
            | ENABLE_EXTENDED_FLAGS
            | ENABLE_WINDOW_INPUT
            | ENABLE_VIRTUAL_TERMINAL_INPUT
    })?;
    let dimensions = size()?;
    pipe.write_all(&encode_frame(&ClientMessage::Attach {
        term: "xterm-256color".into(),
        cols: dimensions.0,
        rows: dimensions.1,
    }))?;
    let mut input = pipe.try_clone()?;
    std::thread::spawn(move || {
        if let Err(error) = keyboard(&mut input, dimensions) {
            eprintln!("uniterm keyboard: {error}");
        }
        let _ = input.write_all(&encode_frame(&ClientMessage::Detach));
    });
    let mut out = io::stdout().lock();
    out.write_all(b"\x1b[?1049h")?;
    let result = receive(pipe, |message| {
        match message {
            ServerMessage::RenderOps(bytes) => {
                out.write_all(&bytes)?;
                out.flush()?;
            }
            ServerMessage::Bell => {
                out.write_all(b"\x07")?;
                out.flush()?;
            }
            ServerMessage::Detached | ServerMessage::Exited => return Ok(true),
            _ => {}
        }
        Ok(false)
    });
    let leave = out
        .write_all(b"\x1b[?2004l\x1b[?1l\x1b[0m\x1b[?25h\x1b[?1049l")
        .and_then(|()| out.flush());
    result.and(leave)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vt_records_keep_unicode_and_paste_literal_across_reads() {
        let mut keys = Keys {
            prefix: false,
            high_surrogate: None,
            paste: KeyboardInput::default(),
        };
        let mut output = Vec::new();
        let mut key = KEY_EVENT_RECORD {
            bKeyDown: 1,
            wRepeatCount: 1,
            ..Default::default()
        };
        for unit in "\x1b[200~\x01d\x1b[201~".encode_utf16() {
            key.uChar.UnicodeChar = unit;
            assert!(!keys.record(key, &mut output));
        }
        key.bKeyDown = 0;
        key.wVirtualKeyCode = 0xe7;
        for unit in "🗂".encode_utf16() {
            key.uChar.UnicodeChar = unit;
            assert!(!keys.record(key, &mut output));
        }
        key.bKeyDown = 1;
        key.uChar.UnicodeChar = 1;
        assert!(!keys.record(key, &mut output));
        key.uChar.UnicodeChar = u16::from(b'd');
        assert!(keys.record(key, &mut output));
        assert_eq!(output, "\x1b[200~\x01d\x1b[201~🗂".as_bytes());
    }
}
