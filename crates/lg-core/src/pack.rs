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
use std::io::{BufWriter, Write};
#[cfg(not(unix))]
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::durability::{Durability, PlatformDurability};
use crate::hash::Blake3;
use crate::{Error, Result};

pub const PACK_MAGIC: &[u8; 4] = b"LPK1";
pub const PACK_HEADER_LEN: usize = 4 + 32 + 4; // magic + hash + len = 40 bytes
pub const PACK_FOOTER_LEN: usize = 4; // crc32c
const PACK_WRITE_BUF: usize = 256 * 1024;

/// Writer for building an append-only `.pack` container file.
pub struct PackWriter {
    path: PathBuf,
    pack_id: String,
    file: BufWriter<File>,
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
            file: BufWriter::with_capacity(PACK_WRITE_BUF, file),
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

    /// Current byte size written to this packfile.
    pub fn bytes_written(&self) -> u64 {
        self.offset
    }

    /// Where this pack is being written.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Finish writing, flush to storage, and return the index entries.
    pub fn finish(self) -> Result<Vec<(Blake3, String, u64, u32)>> {
        self.finish_with(&PlatformDurability)
    }

    /// Finish using the engine's platform durability policy.
    pub fn finish_with<D: Durability>(
        mut self,
        durability: &D,
    ) -> Result<Vec<(Blake3, String, u64, u32)>> {
        self.file.flush().map_err(|e| Error::io(&self.path, e))?;
        durability
            .sync_file(self.file.get_ref())
            .map_err(|e| Error::io(&self.path, e))?;
        Ok(self.entries)
    }
}

#[cfg(unix)]
fn read_exact_at_offset(file: &File, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(not(unix))]
fn read_exact_at_offset(file: &File, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
    let mut reader = file;
    reader.seek(SeekFrom::Start(offset))?;
    reader.read_exact(buf)
}

/// Read and verify one pack entry from an already-open packfile handle in a single read.
pub fn read_pack_blob_from_file(
    file: &File,
    pack_path: &Path,
    offset: u64,
    expected_len: u32,
    expected_hash: &Blake3,
) -> Result<Vec<u8>> {
    let frame_len = PACK_HEADER_LEN + expected_len as usize + PACK_FOOTER_LEN;
    let mut frame = vec![0u8; frame_len];
    read_exact_at_offset(file, offset, &mut frame).map_err(|e| Error::io(pack_path, e))?;

    let header = &frame[..PACK_HEADER_LEN];
    if &header[0..4] != PACK_MAGIC {
        return Err(Error::BlobCorrupt {
            path: pack_path.to_path_buf(),
            expected: expected_hash.to_hex(),
            actual: "invalid_pack_magic".to_string(),
        });
    }

    if &header[4..36] != expected_hash.as_bytes() {
        let mut stored_hash = [0u8; 32];
        stored_hash.copy_from_slice(&header[4..36]);
        return Err(Error::BlobCorrupt {
            path: pack_path.to_path_buf(),
            expected: expected_hash.to_hex(),
            actual: Blake3::from_bytes(stored_hash).to_hex(),
        });
    }

    let stored_len = u32::from_le_bytes([header[36], header[37], header[38], header[39]]);
    if stored_len != expected_len {
        return Err(Error::BlobCorrupt {
            path: pack_path.to_path_buf(),
            expected: expected_hash.to_hex(),
            actual: format!("len_mismatch_{stored_len}"),
        });
    }

    let payload_end = PACK_HEADER_LEN + expected_len as usize;
    let payload = &frame[PACK_HEADER_LEN..payload_end];
    let footer = &frame[payload_end..];

    let expected_crc = u32::from_le_bytes([footer[0], footer[1], footer[2], footer[3]]);
    let mut actual_crc = crc32c::crc32c(header);
    actual_crc = crc32c::crc32c_append(actual_crc, payload);

    if actual_crc != expected_crc {
        return Err(Error::BlobCorrupt {
            path: pack_path.to_path_buf(),
            expected: expected_hash.to_hex(),
            actual: format!("crc_mismatch_{actual_crc:08x}"),
        });
    }

    let actual_hash = Blake3::of(payload);
    if &actual_hash != expected_hash {
        return Err(Error::BlobCorrupt {
            path: pack_path.to_path_buf(),
            expected: expected_hash.to_hex(),
            actual: actual_hash.to_hex(),
        });
    }

    // Shift payload in-place to avoid allocating a second buffer.
    frame.copy_within(PACK_HEADER_LEN..payload_end, 0);
    frame.truncate(expected_len as usize);
    Ok(frame)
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
    let file = File::open(&pack_path).map_err(|e| Error::io(&pack_path, e))?;
    read_pack_blob_from_file(&file, &pack_path, offset, expected_len, expected_hash)
}

/// Byte length of one pack entry with a payload of `len` bytes.
pub const fn entry_size(len: u32) -> u64 {
    PACK_HEADER_LEN as u64 + len as u64 + PACK_FOOTER_LEN as u64
}

/// A region of a pack that did not verify during a scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackDamage {
    pub path: PathBuf,
    pub offset: u64,
    pub reason: &'static str,
}

/// Verified entries recovered from packs, plus every damaged region found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackScan {
    pub entries: Vec<(Blake3, String, u64, u32)>,
    pub damage: Vec<PackDamage>,
}

enum EntryAt {
    Valid { hash: Blake3, len: u32 },
    Damaged(&'static str),
    End,
}

/// Parse and fully verify the entry starting at `offset`, reusing `scratch`.
fn entry_at(
    file: &mut File,
    path: &Path,
    offset: u64,
    file_len: u64,
    scratch: &mut Vec<u8>,
) -> Result<EntryAt> {
    if offset >= file_len {
        return Ok(EntryAt::End);
    }
    let overhead = (PACK_HEADER_LEN + PACK_FOOTER_LEN) as u64;
    let remaining = file_len - offset;
    if remaining < overhead {
        return Ok(EntryAt::Damaged("truncated entry"));
    }
    let mut header = [0u8; PACK_HEADER_LEN];
    read_exact_at_offset(file, offset, &mut header).map_err(|e| Error::io(path, e))?;
    if &header[0..4] != PACK_MAGIC {
        return Ok(EntryAt::Damaged("invalid entry magic"));
    }
    let mut hash_bytes = [0u8; 32];
    hash_bytes.copy_from_slice(&header[4..36]);
    let hash = Blake3::from_bytes(hash_bytes);
    let len = u32::from_le_bytes([header[36], header[37], header[38], header[39]]);
    if u64::from(len) > remaining - overhead {
        return Ok(EntryAt::Damaged(
            "entry length runs past the end of the pack",
        ));
    }

    let body_and_footer = len as usize + PACK_FOOTER_LEN;
    scratch.resize(body_and_footer, 0);
    read_exact_at_offset(file, offset + PACK_HEADER_LEN as u64, scratch)
        .map_err(|e| Error::io(path, e))?;
    let payload = &scratch[..len as usize];
    let footer = &scratch[len as usize..];

    let expected_crc = u32::from_le_bytes([footer[0], footer[1], footer[2], footer[3]]);
    let mut actual_crc = crc32c::crc32c(&header);
    actual_crc = crc32c::crc32c_append(actual_crc, payload);
    if actual_crc != expected_crc {
        return Ok(EntryAt::Damaged("entry checksum mismatch"));
    }
    // The CRC protects the frame against accidental damage; the content hash
    // protects the address/content contract. Never index a payload under a
    // hash it does not have.
    if Blake3::of(payload) != hash {
        return Ok(EntryAt::Damaged("entry content does not match its hash"));
    }
    Ok(EntryAt::Valid { hash, len })
}

/// Offset of the next entry magic at or after `from`, if any.
fn next_magic(
    file: &mut File,
    path: &Path,
    from: u64,
    file_len: u64,
    window: &mut [u8],
) -> Result<Option<u64>> {
    let mut pos = from;
    while pos + PACK_MAGIC.len() as u64 <= file_len {
        let want = window.len().min((file_len - pos) as usize);
        read_exact_at_offset(file, pos, &mut window[..want]).map_err(|e| Error::io(path, e))?;
        if let Some(i) = window[..want]
            .windows(PACK_MAGIC.len())
            .position(|w| w == PACK_MAGIC)
        {
            return Ok(Some(pos + i as u64));
        }
        if want < window.len() {
            break;
        }
        // Overlap so a magic straddling two windows is still found.
        pos += (want - (PACK_MAGIC.len() - 1)) as u64;
    }
    Ok(None)
}

/// Walk every entry of `<pack_id>.pack`, verifying each in full.
///
/// Every entry is self-verifying (CRC32C over the frame, BLAKE3 over the
/// payload against the hash it is filed under), so damage does not end the
/// scan: it is recorded, and the scan resumes at the next position holding an
/// entry that verifies. Intact entries after a damaged one stay reachable,
/// and a resynchronized entry can never be served under the wrong hash.
pub fn scan_pack_report(pack_path: &Path, pack_id: &str) -> Result<PackScan> {
    let mut scan = PackScan::default();
    let mut file = match File::open(pack_path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(scan),
        Err(e) => return Err(Error::io(pack_path, e)),
    };
    let file_len = file.metadata().map_err(|e| Error::io(pack_path, e))?.len();

    let mut offset = 0u64;
    let mut scratch = Vec::new();
    let mut window = vec![0u8; 64 * 1024];
    loop {
        match entry_at(&mut file, pack_path, offset, file_len, &mut scratch)? {
            EntryAt::End => break,
            EntryAt::Valid { hash, len } => {
                scan.entries.push((hash, pack_id.to_string(), offset, len));
                offset += entry_size(len);
            }
            EntryAt::Damaged(reason) => {
                scan.damage.push(PackDamage {
                    path: pack_path.to_path_buf(),
                    offset,
                    reason,
                });
                let mut probe = offset + 1;
                let mut resumed = None;
                while let Some(candidate) =
                    next_magic(&mut file, pack_path, probe, file_len, &mut window)?
                {
                    if let EntryAt::Valid { .. } =
                        entry_at(&mut file, pack_path, candidate, file_len, &mut scratch)?
                    {
                        resumed = Some(candidate);
                        break;
                    }
                    probe = candidate + 1;
                }
                match resumed {
                    Some(candidate) => offset = candidate,
                    None => break,
                }
            }
        }
    }
    Ok(scan)
}

/// Verified entries of one pack. See [`scan_pack_report`] for damage details.
pub fn scan_pack_file(pack_path: &Path, pack_id: &str) -> Result<Vec<(Blake3, String, u64, u32)>> {
    Ok(scan_pack_report(pack_path, pack_id)?.entries)
}

/// `(pack_id, path)` of every `.pack` file in the pack directory.
pub fn list_pack_files(packs_dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let dir = match std::fs::read_dir(packs_dir) {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io(packs_dir, e)),
    };
    let mut out = Vec::new();
    for entry in dir {
        let path = entry.map_err(|e| Error::io(packs_dir, e))?.path();
        if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("pack") {
            if let Some(pack_id) = path.file_stem().and_then(|s| s.to_str()) {
                out.push((pack_id.to_string(), path.clone()));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Scan the pack directory, skipping packs for which `skip` returns `true`.
pub fn scan_pack_dir_report(packs_dir: &Path, skip: &dyn Fn(&str) -> bool) -> Result<PackScan> {
    let mut all = PackScan::default();
    for (pack_id, path) in list_pack_files(packs_dir)? {
        if skip(&pack_id) {
            continue;
        }
        let scan = scan_pack_report(&path, &pack_id)?;
        all.entries.extend(scan.entries);
        all.damage.extend(scan.damage);
    }
    Ok(all)
}

/// Flush pack files found on disk. Whoever wrote them may have died before doing
/// so, and a pack the index knows is relied on to hold the only copy.
pub(crate) fn flush_packs<D: Durability>(
    packs_dir: &Path,
    pack_ids: &std::collections::BTreeSet<&str>,
    durability: &D,
) -> Result<()> {
    for pack_id in pack_ids {
        let path = packs_dir.join(format!("{pack_id}.pack"));
        OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|file| durability.sync_file(&file))
            .map_err(|e| Error::io(&path, e))?;
    }
    durability
        .sync_dir(packs_dir)
        .map_err(|e| Error::io(packs_dir, e))
}

/// Scan `blobs/packs/*.pack` to recover all pack index records on index rebuild.
pub fn scan_pack_dir(packs_dir: &Path) -> Result<Vec<(Blake3, String, u64, u32)>> {
    Ok(scan_pack_dir_report(packs_dir, &|_| false)?.entries)
}
