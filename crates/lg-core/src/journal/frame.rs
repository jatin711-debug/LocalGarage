//! Record framing.
//!
//! ```text
//! +--------+--------+------+-------+---------------------+
//! | len u32| crc u32| kind | flags | payload             |
//! +--------+--------+------+-------+---------------------+
//!   crc32c covers kind, flags, and payload
//! ```
//!
//! The LSN is deliberately absent: it is implied by position.

use std::io::{self, Read};

use crate::{Error, Result};

/// Hard cap on one record. Inline object bodies are far below this; the cap
/// exists so a corrupt length field cannot make us allocate wildly.
pub const MAX_RECORD_LEN: usize = 1 << 20;

pub const FRAME_HEADER_LEN: usize = 10;

/// Record kinds below this are critical: an unknown one must abort replay
/// rather than be skipped, or a newer build would silently lose state.
pub const FIRST_OPTIONAL_KIND: u8 = 128;

pub const fn is_critical(kind: u8) -> bool {
    kind < FIRST_OPTIONAL_KIND
}

pub const fn frame_len(payload_len: usize) -> usize {
    FRAME_HEADER_LEN + payload_len
}

fn checksum(kind: u8, flags: u8, payload: &[u8]) -> u32 {
    let head = crc32c::crc32c(&[kind, flags]);
    crc32c::crc32c_append(head, payload)
}

pub fn encode_into(out: &mut Vec<u8>, kind: u8, flags: u8, payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_RECORD_LEN {
        return Err(Error::RecordTooLarge {
            len: payload.len(),
            max: MAX_RECORD_LEN,
        });
    }
    out.reserve(FRAME_HEADER_LEN + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&checksum(kind, flags, payload).to_le_bytes());
    out.push(kind);
    out.push(flags);
    out.extend_from_slice(payload);
    Ok(())
}

/// What one framing attempt found.
///
/// `Incomplete` and `Corrupt` are both normal at the tail of a journal that was
/// open when the process died. Neither is an error; both mean stop here.
#[derive(Debug)]
pub enum FrameOutcome {
    /// Payload has been read into the scratch buffer.
    Record { kind: u8, flags: u8 },
    /// Ran out of bytes partway through. A torn tail.
    Incomplete,
    /// Framing is intact enough to read but the contents are wrong.
    Corrupt(&'static str),
}

/// Cheap test for whether a whole frame could start here, for scanning bytes
/// whose framing is lost. Only a matching checksum makes it a record.
pub(crate) fn looks_like_record(bytes: &[u8]) -> bool {
    let Some(header) = bytes.first_chunk::<FRAME_HEADER_LEN>() else {
        return false;
    };
    let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    // No version has ever written a flag, and no record has an empty payload.
    len > 0 && len <= MAX_RECORD_LEN && len <= bytes.len() - FRAME_HEADER_LEN && header[9] == 0
}

pub fn read_frame(reader: &mut impl Read, scratch: &mut Vec<u8>) -> io::Result<FrameOutcome> {
    let mut header = [0u8; FRAME_HEADER_LEN];
    if !read_full_or_eof(reader, &mut header)? {
        return Ok(FrameOutcome::Incomplete);
    }

    let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    let crc = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    let kind = header[8];
    let flags = header[9];

    if len > MAX_RECORD_LEN {
        return Ok(FrameOutcome::Corrupt("record length exceeds the cap"));
    }

    scratch.clear();
    scratch.resize(len, 0);
    if !read_full_or_eof(reader, scratch)? {
        return Ok(FrameOutcome::Incomplete);
    }

    if checksum(kind, flags, scratch) != crc {
        return Ok(FrameOutcome::Corrupt("checksum mismatch"));
    }

    Ok(FrameOutcome::Record { kind, flags })
}

/// Fill `buf`, or report that the reader ended first. Unlike `read_exact` this
/// distinguishes a short tail from a real io failure, which is the distinction
/// recovery depends on.
fn read_full_or_eof(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => return Ok(false),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}
