//! Packfile container for small-blob aggregation.
//!
//! Layout of an entry inside `<pack_id>.pack`:
//! ```text
//! [4-byte magic b"LPK1"]
//! [32-byte BLAKE3 hash]
//! [4-byte payload length (u32 little-endian)]
//! [N bytes payload]
//! [4-byte CRC32C checksum of above fields]
//! ```

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::hash::Blake3;
use crate::{Error, Result};

pub const PACK_MAGIC: &[u8; 4] = b"LPK1";
pub const PACK_HEADER_LEN: usize = 4 + 32 + 4; // magic + hash + len = 40 bytes
pub const PACK_FOOTER_LEN: usize = 4; // crc32c

/// Writer for building an append-only `.pack` container file.
pub struct PackWriter {
    path: PathBuf,
    pack_id: String,
    file: File,
    offset: u64,
    entries: Vec<(Blake3, String, u64, u32)>,
}

impl PackWriter {
    pub fn create(packs_dir: &Path, pack_id: &str) -> Result<Self> {
        std::fs::create_dir_all(packs_dir).map_err(|e| Error::io(packs_dir, e))?;
        let path = packs_dir.join(format!("{pack_id}.pack"));
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .map_err(|e| Error::io(&path, e))?;

        Ok(PackWriter {
            path,
            pack_id: pack_id.to_string(),
            file,
            offset: 0,
            entries: Vec::new(),
        })
    }

    /// Append a blob payload to the packfile.
    pub fn append(&mut self, hash: &Blake3, data: &[u8]) -> Result<u64> {
        let entry_offset = self.offset;
        let len = data.len() as u32;

        let mut header = [0u8; PACK_HEADER_LEN];
        header[0..4].copy_from_slice(PACK_MAGIC);
        header[4..36].copy_from_slice(hash.as_bytes());
        header[36..40].copy_from_slice(&len.to_le_bytes());

        // Calculate CRC32C over header and data
        let mut hasher = crc32c::crc32c(&header);
        hasher = crc32c::crc32c_append(hasher, data);
        let crc = hasher.to_le_bytes();

        self.file
            .write_all(&header)
            .map_err(|e| Error::io(&self.path, e))?;
        self.file
            .write_all(data)
            .map_err(|e| Error::io(&self.path, e))?;
        self.file
            .write_all(&crc)
            .map_err(|e| Error::io(&self.path, e))?;

        let entry_size = PACK_HEADER_LEN as u64 + len as u64 + PACK_FOOTER_LEN as u64;
        self.offset += entry_size;
        self.entries
            .push((*hash, self.pack_id.clone(), entry_offset, len));

        Ok(entry_offset)
    }

    /// Finish writing, flush to storage, and return the index entries.
    pub fn finish(mut self) -> Result<Vec<(Blake3, String, u64, u32)>> {
        self.file.flush().map_err(|e| Error::io(&self.path, e))?;
        self.file.sync_all().map_err(|e| Error::io(&self.path, e))?;
        Ok(self.entries)
    }
}

/// Read a blob directly from a `.pack` container with cryptographic verification.
pub fn read_pack_blob(
    packs_dir: &Path,
    pack_id: &str,
    offset: u64,
    expected_len: u32,
    expected_hash: &Blake3,
) -> Result<Vec<u8>> {
    let pack_path = packs_dir.join(format!("{pack_id}.pack"));
    let mut file = File::open(&pack_path).map_err(|e| Error::io(&pack_path, e))?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| Error::io(&pack_path, e))?;

    let mut header = [0u8; PACK_HEADER_LEN];
    file.read_exact(&mut header)
        .map_err(|e| Error::io(&pack_path, e))?;

    if &header[0..4] != PACK_MAGIC {
        return Err(Error::BlobCorrupt {
            path: pack_path,
            expected: expected_hash.to_hex(),
            actual: "invalid_pack_magic".to_string(),
        });
    }

    let stored_len = u32::from_le_bytes([header[36], header[37], header[38], header[39]]);
    if stored_len != expected_len {
        return Err(Error::BlobCorrupt {
            path: pack_path,
            expected: expected_hash.to_hex(),
            actual: format!("len_mismatch_{stored_len}"),
        });
    }

    let mut payload = vec![0u8; expected_len as usize];
    file.read_exact(&mut payload)
        .map_err(|e| Error::io(&pack_path, e))?;

    let mut footer = [0u8; PACK_FOOTER_LEN];
    file.read_exact(&mut footer)
        .map_err(|e| Error::io(&pack_path, e))?;

    let expected_crc = u32::from_le_bytes(footer);
    let mut actual_crc = crc32c::crc32c(&header);
    actual_crc = crc32c::crc32c_append(actual_crc, &payload);

    if actual_crc != expected_crc {
        return Err(Error::BlobCorrupt {
            path: pack_path,
            expected: expected_hash.to_hex(),
            actual: format!("crc_mismatch_{actual_crc:08x}"),
        });
    }

    let actual_hash = Blake3::of(&payload);
    if &actual_hash != expected_hash {
        return Err(Error::BlobCorrupt {
            path: pack_path,
            expected: expected_hash.to_hex(),
            actual: actual_hash.to_hex(),
        });
    }

    Ok(payload)
}
