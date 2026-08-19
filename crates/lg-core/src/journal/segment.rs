//! Journal segment naming and the fixed-size segment header.
//!
//! The header is plain little-endian binary rather than a serde format so a
//! segment stays readable by a hex editor and by future builds, even if the
//! record codec changes underneath it.

use std::path::Path;

use crate::{Error, NodeId, Result};

pub const MAGIC: [u8; 8] = *b"LGJRNL01";
pub const FORMAT_VERSION: u16 = 1;
pub const SEGMENT_HEADER_LEN: usize = 46;
pub const SEGMENT_EXT: &str = "jrn";

/// Self-describing preamble on every segment, so a segment copied off the
/// machine alone still says what it is and who wrote it.
///
/// ```text
///  0..8   magic       LGJRNL01
///  8..10  format_version   u16 le
/// 10..26  node_id          16 bytes
/// 26..34  first_lsn        u64 le
/// 34..42  created_at_ms    u64 le
/// 42..46  crc32c over bytes 0..42
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentHeader {
    pub format_version: u16,
    pub node_id: NodeId,
    pub first_lsn: u64,
    pub created_at_unix_ms: u64,
}

impl SegmentHeader {
    pub fn new(node_id: NodeId, first_lsn: u64, created_at_unix_ms: u64) -> Self {
        SegmentHeader {
            format_version: FORMAT_VERSION,
            node_id,
            first_lsn,
            created_at_unix_ms,
        }
    }

    pub fn encode(&self) -> [u8; SEGMENT_HEADER_LEN] {
        let mut out = [0u8; SEGMENT_HEADER_LEN];
        out[0..8].copy_from_slice(&MAGIC);
        out[8..10].copy_from_slice(&self.format_version.to_le_bytes());
        out[10..26].copy_from_slice(self.node_id.as_bytes());
        out[26..34].copy_from_slice(&self.first_lsn.to_le_bytes());
        out[34..42].copy_from_slice(&self.created_at_unix_ms.to_le_bytes());
        let crc = crc32c::crc32c(&out[0..42]);
        out[42..46].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// Decode and validate. Checks run in the order that produces the most
    /// useful error: wrong file, then damage, then version.
    pub fn decode(bytes: &[u8], path: &Path) -> Result<Self> {
        if bytes.len() < SEGMENT_HEADER_LEN || bytes[0..8] != MAGIC {
            return Err(Error::BadMagic {
                path: path.to_path_buf(),
            });
        }

        let stored_crc = u32::from_le_bytes([bytes[42], bytes[43], bytes[44], bytes[45]]);
        if crc32c::crc32c(&bytes[0..42]) != stored_crc {
            return Err(Error::CorruptSegmentHeader {
                path: path.to_path_buf(),
            });
        }

        let format_version = u16::from_le_bytes([bytes[8], bytes[9]]);
        if format_version != FORMAT_VERSION {
            return Err(Error::UnsupportedFormat {
                path: path.to_path_buf(),
                found: format_version,
                supported: FORMAT_VERSION,
            });
        }

        let mut node = [0u8; 16];
        node.copy_from_slice(&bytes[10..26]);

        let first_lsn = u64::from_le_bytes([
            bytes[26], bytes[27], bytes[28], bytes[29], bytes[30], bytes[31], bytes[32], bytes[33],
        ]);
        let created_at_unix_ms = u64::from_le_bytes([
            bytes[34], bytes[35], bytes[36], bytes[37], bytes[38], bytes[39], bytes[40], bytes[41],
        ]);

        Ok(SegmentHeader {
            format_version,
            node_id: NodeId::from_bytes(node),
            first_lsn,
            created_at_unix_ms,
        })
    }
}

/// Zero-padded decimal so lexical order matches LSN order.
pub fn segment_file_name(first_lsn: u64) -> String {
    format!("{first_lsn:016}.{SEGMENT_EXT}")
}

/// Returns the first LSN encoded in a segment file name, or `None` if the file
/// is not a segment. Anything else in the directory is left strictly alone.
pub fn parse_segment_file_name(path: &Path) -> Option<u64> {
    if path.extension()?.to_str()? != SEGMENT_EXT {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    if stem.len() != 16 || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse::<u64>().ok()
}
