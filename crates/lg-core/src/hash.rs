//! Content addresses.
//!
//! One type, used for chunk hashes, object content hashes, and blob file names,
//! so a hash can never be silently confused with any other 32 bytes.

use std::fmt;

use serde::{Deserialize, Serialize};

/// A BLAKE3 hash of some bytes, standalone.
///
/// Deliberately *not* a subtree chaining value from a larger hash tree: BLAKE3
/// mixes a chunk counter into leaf compression, so a subtree value depends on
/// its byte offset within the object, and identical bytes at different offsets
/// would hash differently. That would cost us dedup. See DESIGN.md.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Blake3([u8; 32]);

impl Blake3 {
    pub const LEN: usize = 32;
    pub const HEX_LEN: usize = 64;

    /// Hash a complete buffer.
    pub fn of(bytes: &[u8]) -> Self {
        Blake3(*blake3::hash(bytes).as_bytes())
    }

    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Blake3(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Format as 64 lowercase ASCII hex bytes on the stack without allocating.
    pub fn to_hex_bytes(self) -> [u8; Self::HEX_LEN] {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = [0u8; Self::HEX_LEN];
        for (i, &byte) in self.0.iter().enumerate() {
            out[i * 2] = HEX[(byte >> 4) as usize];
            out[i * 2 + 1] = HEX[(byte & 0x0f) as usize];
        }
        out
    }

    pub fn to_hex(self) -> String {
        let bytes = self.to_hex_bytes();
        // SAFETY: `to_hex_bytes` writes only ASCII '0'-'9' and 'a'-'f'.
        String::from_utf8(bytes.to_vec()).unwrap_or_default()
    }

    /// Parse a lowercase hex blob name. Rejects uppercase deliberately: the data
    /// directory may be case-insensitive, so one canonical spelling is the only
    /// way two names cannot collide into one file.
    pub fn from_hex(s: &str) -> Option<Self> {
        let raw = s.as_bytes();
        if raw.len() != Self::HEX_LEN {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            let hi = decode_lower_nibble(raw[i * 2])?;
            let lo = decode_lower_nibble(raw[i * 2 + 1])?;
            *byte = (hi << 4) | lo;
        }
        Some(Blake3(out))
    }
}

#[inline]
fn decode_lower_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

impl fmt::Display for Blake3 {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let bytes = self.to_hex_bytes();
        let s = std::str::from_utf8(&bytes).unwrap_or("");
        f.write_str(s)
    }
}

impl fmt::Debug for Blake3 {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        // Short form: enough to correlate across logs, not enough to mistake
        // for the full address.
        let bytes = self.to_hex_bytes();
        let s = std::str::from_utf8(&bytes[..12]).unwrap_or("");
        write!(f, "Blake3({s}..)")
    }
}

/// Streaming hasher, so a chunk can be hashed as it arrives rather than after
/// it is buffered.
#[derive(Default)]
pub struct Blake3Hasher(blake3::Hasher);

impl Blake3Hasher {
    pub fn new() -> Self {
        Blake3Hasher(blake3::Hasher::new())
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub fn finish(&self) -> Blake3 {
        Blake3(*self.0.finalize().as_bytes())
    }
}
