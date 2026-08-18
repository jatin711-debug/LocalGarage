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

    pub fn to_hex(self) -> String {
        let mut out = String::with_capacity(Self::HEX_LEN);
        for byte in self.0 {
            use fmt::Write;
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    /// Parse a lowercase hex blob name. Rejects uppercase deliberately: the data
    /// directory may be case-insensitive, so one canonical spelling is the only
    /// way two names cannot collide into one file.
    pub fn from_hex(s: &str) -> Option<Self> {
        if s.len() != Self::HEX_LEN {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            let pair = s.get(i * 2..i * 2 + 2)?;
            if pair.bytes().any(|b| b.is_ascii_uppercase()) {
                return None;
            }
            *byte = u8::from_str_radix(pair, 16).ok()?;
        }
        Some(Blake3(out))
    }
}

impl fmt::Display for Blake3 {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Blake3 {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        // Short form: enough to correlate across logs, not enough to mistake
        // for the full address.
        let hex = self.to_hex();
        write!(f, "Blake3({}..)", &hex[..12])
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
