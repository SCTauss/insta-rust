//! Host-side guest I/O channel: stdout, panic reports, input stream, and state handoff.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// x86 I/O port for guest stdout byte writes (COM1 convention).
pub const STDOUT_PORT: u16 = 0x3F8;

/// x86 I/O port for guest panic message writes.
pub const PANIC_PORT: u16 = 0x3F9;

/// x86 I/O port for host-to-guest input byte reads (`0` signals EOF).
pub const INPUT_PORT: u16 = 0x3FA;

/// x86 I/O port for guest-to-host versioned state-handoff byte writes.
pub const STATE_OUT_PORT: u16 = 0x3FB;

/// x86 I/O port for host-to-guest versioned state-handoff reads (`[len][version][bytes]`).
pub const STATE_IN_PORT: u16 = 0x3FC;

/// x86 I/O port polled by long-running guests to detect a pending live-reload handoff (`1` = export & halt).
pub const HANDOFF_SIGNAL_PORT: u16 = 0x3FD;

/// Maximum bytes buffered per output/panic/state stream to bound host memory on runaway guests.
pub(crate) const MAX_CAPTURE_BYTES: usize = 1024 * 1024;

/// Versioned opaque byte slice transferred across blue-green live reloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateBlob {
    pub version: u32,
    pub bytes: Vec<u8>,
}

/// Accumulates host-captured output/panic/state streams and serves input/state bytes to a guest.
#[derive(Debug, Default)]
pub struct Channel {
    stdout: Vec<u8>,
    panic: Vec<u8>,
    input: Vec<u8>,
    cursor: usize,
    state_out: Vec<u8>,
    state_in_buf: Vec<u8>,
    state_in_cursor: usize,
    handoff_requested: Option<Arc<AtomicBool>>,
}

impl Channel {
    /// Creates an I/O channel with optional incoming [`StateBlob`] and handoff signal flag.
    pub fn with_handoff(
        input: &[u8],
        state_in: Option<&StateBlob>,
        handoff_requested: Option<Arc<AtomicBool>>,
    ) -> Self {
        let state_in_buf = match state_in {
            Some(blob) => {
                let total_len = (4 + blob.bytes.len()) as u32;
                let mut buf = Vec::with_capacity(4 + 4 + blob.bytes.len());
                buf.extend_from_slice(&total_len.to_le_bytes());
                buf.extend_from_slice(&blob.version.to_le_bytes());
                buf.extend_from_slice(&blob.bytes);
                buf
            }
            None => vec![0, 0, 0, 0],
        };
        Self {
            stdout: Vec::new(),
            panic: Vec::new(),
            input: input.to_vec(),
            cursor: 0,
            state_out: Vec::new(),
            state_in_buf,
            state_in_cursor: 0,
            handoff_requested,
        }
    }

    /// Records a guest `out` exit targeting [`STDOUT_PORT`], [`PANIC_PORT`], or [`STATE_OUT_PORT`].
    pub fn write_port(&mut self, port: u16, size_bytes: u8, value: u32) {
        let target = match port {
            STDOUT_PORT => &mut self.stdout,
            PANIC_PORT => &mut self.panic,
            STATE_OUT_PORT => &mut self.state_out,
            _ => return,
        };
        let len = usize::from(size_bytes).min(size_of::<u32>());
        let room = MAX_CAPTURE_BYTES.saturating_sub(target.len());
        let take = len.min(room);
        if take > 0 {
            target.extend_from_slice(&value.to_le_bytes()[..take]);
        }
    }

    /// Serves a guest `in` exit from [`INPUT_PORT`], [`STATE_IN_PORT`], or [`HANDOFF_SIGNAL_PORT`].
    pub fn read_port(&mut self, port: u16, size_bytes: u8) -> u32 {
        match port {
            INPUT_PORT => read_le_chunk(&self.input, &mut self.cursor, size_bytes),
            STATE_IN_PORT => {
                read_le_chunk(&self.state_in_buf, &mut self.state_in_cursor, size_bytes)
            }
            HANDOFF_SIGNAL_PORT => u32::from(
                self.handoff_requested
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::SeqCst)),
            ),
            _ => 0,
        }
    }

    /// Returns the captured guest panic message, if any bytes were written to [`PANIC_PORT`].
    pub fn panic_message(&self) -> Option<String> {
        if self.panic.is_empty() {
            return None;
        }
        Some(String::from_utf8_lossy(&self.panic).trim().to_string())
    }

    /// Decodes an exported [`StateBlob`] (`[version: u32][bytes...]`) if written to [`STATE_OUT_PORT`].
    pub fn exported_state(&self) -> Option<StateBlob> {
        if self.state_out.len() < 4 {
            return None;
        }
        let version = u32::from_le_bytes([
            self.state_out[0],
            self.state_out[1],
            self.state_out[2],
            self.state_out[3],
        ]);
        Some(StateBlob {
            version,
            bytes: self.state_out[4..].to_vec(),
        })
    }

    /// Borrows all bytes captured from [`STDOUT_PORT`] so far.
    pub fn stdout(&self) -> &[u8] {
        &self.stdout
    }

    /// Returns all bytes captured from [`STDOUT_PORT`].
    pub fn into_stdout(self) -> Vec<u8> {
        self.stdout
    }
}

fn read_le_chunk(buf: &[u8], cursor: &mut usize, size_bytes: u8) -> u32 {
    let count = usize::from(size_bytes).clamp(1, size_of::<u32>());
    let mut bytes = [0u8; 4];
    for slot in &mut bytes[..count] {
        if let Some(&b) = buf.get(*cursor) {
            *slot = b;
            *cursor += 1;
        }
    }
    u32::from_le_bytes(bytes)
}
