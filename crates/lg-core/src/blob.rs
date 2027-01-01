//! The blob store: self-verifying immutable payloads.
//!
//! This store has no opinions. It cannot tell you which blobs are live, which
//! object references them, or whether anything is missing — only the journal
//! knows that. What it can guarantee is that it never hands back bytes that do
//! not hash to the name they were filed under.
//!
//! That property is why a torn blob write needs no atomicity to be *correct*:
//! a half-written blob simply fails to hash to its own name, so it is detected
//! rather than silently served. The atomic move exists for tidiness, and to keep
//! partial files out of the address space where the scrubber would flag them.
//!
//! Layout, two-level fanout so no directory holds millions of entries:
//!
//! ```text
//! blobs/ab/cd/abcd...<64 lowercase hex>
//! ```

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::durability::Durability;
use crate::hash::{Blake3, Blake3Hasher};
use crate::{Error, Result};

/// Staging subdirectory used by writes that are not part of a client session.
const DIRECT_STAGING: &str = "_direct";

/// What a scrub pass found for one blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verification {
    Ok {
        len: u64,
    },
    /// The bytes on disk do not hash to the name they are filed under. The blob
    /// is unusable; only a peer can repair it.
    Corrupt {
        expected: Blake3,
        actual: Blake3,
        len: u64,
    },
    Missing,
}

pub struct BlobStore<D: Durability> {
    root: PathBuf,
    staging: PathBuf,
    durability: D,
    direct_seq: AtomicU64,
    /// Whether the names of `blobs/ab` and of every directory in it are
    /// durable, by the first byte of the hash. False until this process has
    /// seen to it: an earlier one may have died before it could.
    shards: [Mutex<bool>; 256],
}

impl<D: Durability> BlobStore<D> {
    /// `root` and `staging` must sit on the same filesystem: the write path
    /// finishes with a rename between them, and a cross-device rename is not a
    /// rename at all.
    pub fn open(root: &Path, staging: &Path, durability: D) -> Result<Self> {
        durability
            .create_dir_all(root)
            .map_err(|e| Error::io(root, e))?;
        std::fs::create_dir_all(staging).map_err(|e| Error::io(staging, e))?;
        Ok(BlobStore {
            root: root.to_path_buf(),
            staging: staging.to_path_buf(),
            durability,
            direct_seq: AtomicU64::new(0),
            shards: [const { Mutex::new(false) }; 256],
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn staging_root(&self) -> &Path {
        &self.staging
    }

    /// Where a blob with this hash lives, whether or not it exists.
    pub fn path_for(&self, hash: &Blake3) -> PathBuf {
        let hex = hash.to_hex();
        self.root.join(&hex[0..2]).join(&hex[2..4]).join(&hex)
    }

    pub fn contains(&self, hash: &Blake3) -> bool {
        self.path_for(hash).is_file()
    }

    /// Read a blob, verifying it against its own name first.
    ///
    /// Never returns unverified bytes. On mismatch this is an error, not a
    /// best-effort read: handing back corrupt bytes is the one failure mode this
    /// whole design exists to prevent.
    pub fn get(&self, hash: &Blake3) -> Result<Vec<u8>> {
        let path = self.path_for(hash);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::BlobMissing {
                    hash: hash.to_hex(),
                })
            }
            Err(e) => return Err(Error::io(&path, e)),
        };

        let actual = Blake3::of(&bytes);
        if actual != *hash {
            return Err(Error::BlobCorrupt {
                path,
                expected: hash.to_hex(),
                actual: actual.to_hex(),
            });
        }
        Ok(bytes)
    }

    /// Hash a stored blob without returning it. The scrubber path.
    pub fn verify(&self, hash: &Blake3) -> Result<Verification> {
        let path = self.path_for(hash);
        let mut buf = vec![0u8; 64 * 1024];
        self.verify_path_with_buf(&path, hash, &mut buf)
    }

    /// Hash a blob at an already-resolved path using a caller-owned scratch buffer.
    pub fn verify_path_with_buf(
        &self,
        path: &Path,
        hash: &Blake3,
        buf: &mut [u8],
    ) -> Result<Verification> {
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Verification::Missing),
            Err(e) => return Err(Error::io(path, e)),
        };

        let mut hasher = Blake3Hasher::new();
        let mut len = 0u64;
        loop {
            let n = file.read(buf).map_err(|e| Error::io(path, e))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            len += n as u64;
        }

        let actual = hasher.finish();
        if actual == *hash {
            Ok(Verification::Ok { len })
        } else {
            Ok(Verification::Corrupt {
                expected: *hash,
                actual,
                len,
            })
        }
    }

    /// Open a staged blob belonging to an upload session.
    pub fn stage(&self, session_id: &str, seq: u32) -> Result<StagedBlob> {
        let dir = self.staging.join(session_id);
        std::fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
        // Staging runs outside the engine, so two requests may stage the same
        // sequence at once; a per-store counter keeps their files apart.
        let unique = self.direct_seq.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{seq:08}.{unique:016}"));
        StagedBlob::create(path)
    }

    /// Open a staged blob with no session behind it.
    fn stage_direct(&self) -> Result<StagedBlob> {
        let dir = self.staging.join(DIRECT_STAGING);
        std::fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
        loop {
            let seq = self.direct_seq.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("{seq:016}"));
            match StagedBlob::create(path) {
                Err(Error::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::AlreadyExists =>
                {
                    // Left over from a previous run. Skip it; the boot sweep
                    // will clear it.
                    continue;
                }
                other => return other,
            }
        }
    }

    /// Force a staged blob to stable storage using this store's durability.
    pub fn seal(&self, staged: StagedBlob) -> Result<SealedBlob> {
        staged.seal(&self.durability)
    }

    /// Move a sealed blob into the store.
    ///
    /// Returns whether the blob was new. An existing blob is reused only after
    /// verifying its contents against its address. Length alone is not an
    /// integrity check: a same-length corrupt resident must be replaced.
    pub fn link(&self, sealed: SealedBlob) -> Result<bool> {
        let target = self.path_for(&sealed.hash);

        if target.exists() {
            match self.verify(&sealed.hash)? {
                Verification::Ok { len } if len == sealed.len => {
                    std::fs::remove_file(&sealed.path).map_err(|e| Error::io(&sealed.path, e))?;
                    self.flush_name(&sealed.hash)?;
                    return Ok(false);
                }
                Verification::Ok { .. } | Verification::Corrupt { .. } | Verification::Missing => {
                    // The resident copy is either corrupt, the wrong length,
                    // or disappeared during verification. Replace it with the
                    // sealed copy whose hash was checked during sealing.
                }
            }
        }

        let parent = self.fan_out_dir(&sealed.hash)?;
        self.durability
            .atomic_replace(&sealed.path, &target)
            .map_err(|e| Error::io(&sealed.path, e))?;
        self.sync_dir(&parent)?;

        crate::failpoint!("blob.after_link");
        Ok(true)
    }

    /// The directory a blob goes into. Its name is durable when this returns,
    /// and so are the names of the directories above it.
    fn fan_out_dir(&self, hash: &Blake3) -> Result<PathBuf> {
        let hex = hash.to_hex();
        let shard = self.root.join(&hex[0..2]);
        let dir = shard.join(&hex[2..4]);

        // Held until the directories are flushed, so nobody can find one that
        // exists but is not durable yet.
        let mut durable = self.shards[usize::from(hash.as_bytes()[0])]
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *durable && dir.is_dir() {
            return Ok(dir);
        }
        let shard_durable = std::mem::replace(&mut *durable, false);
        std::fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
        self.sync_dir(&shard)?;
        if !shard_durable {
            self.sync_dir(&self.root)?;
        }
        *durable = true;
        Ok(dir)
    }

    /// Make the name of a blob found in the store durable. Finding it proves
    /// nothing: whoever linked it may not have flushed the directory yet, or
    /// may have died before it could.
    fn flush_name(&self, hash: &Blake3) -> Result<()> {
        let dir = self.fan_out_dir(hash)?;
        self.sync_dir(&dir)
    }

    /// Store one chunk whose address the caller computed from these exact
    /// in-memory bytes, unless an equivalent copy is already resident.
    ///
    /// A resident copy is reused only after it verifies: a loose blob is
    /// rehashed here, and `packed` must verify a packed copy before answering
    /// `true`. Reusing a verified resident skips the staging write and its
    /// fsync, which is the common case for deduplicated uploads; its name is
    /// still flushed, because nothing says its writer got that far.
    /// Otherwise the bytes are staged, synced, and linked exactly as before,
    /// so the chunk is durable before any commit can reference it.
    ///
    /// Returns whether the chunk was new to the store.
    pub fn store_chunk(
        &self,
        session_id: &str,
        seq: u32,
        bytes: &[u8],
        hash: Blake3,
        packed: &dyn Fn(&Blake3) -> Result<bool>,
    ) -> Result<bool> {
        match self.verify(&hash)? {
            Verification::Ok { len } if len == bytes.len() as u64 => {
                self.flush_name(&hash)?;
                return Ok(false);
            }
            Verification::Ok { .. } | Verification::Corrupt { .. } => {
                // A corrupt or wrong-length resident is replaced below.
            }
            Verification::Missing => {
                if packed(&hash)? {
                    return Ok(false);
                }
            }
        }

        let mut staged = self.stage(session_id, seq)?;
        staged.known = Some(hash);
        staged.write(bytes)?;
        let sealed = staged.seal(&self.durability)?;
        self.link(sealed)
    }

    /// Stage, seal, and link one buffer. Convenience for small writes.
    pub fn put(&self, bytes: &[u8]) -> Result<Blake3> {
        let mut staged = self.stage_direct()?;
        staged.write(bytes)?;
        let sealed = staged.seal(&self.durability)?;
        let hash = sealed.hash;
        self.link(sealed)?;
        Ok(hash)
    }

    /// Read a blob by hash, verifying its cryptographic integrity before streaming any bytes to `out`.
    pub fn read_blob<W: std::io::Write>(&self, hash: &Blake3, out: &mut W) -> Result<Option<u64>> {
        let path = self.path_for(hash);
        let mut file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io(&path, e)),
        };

        let cap = file
            .metadata()
            .ok()
            .and_then(|m| usize::try_from(m.len()).ok())
            .unwrap_or(0);
        let mut data = Vec::with_capacity(cap);
        file.read_to_end(&mut data)
            .map_err(|e| Error::io(&path, e))?;

        let computed = Blake3::of(&data);
        if computed != *hash {
            return Err(Error::BlobCorrupt {
                path,
                expected: hash.to_hex(),
                actual: computed.to_hex(),
            });
        }

        out.write_all(&data).map_err(Error::Stream)?;
        Ok(Some(data.len() as u64))
    }

    /// Atomically repair a blob by writing verified bytes from a peer.
    pub fn repair_blob(&self, hash: &Blake3, bytes: &[u8]) -> Result<()> {
        let computed = Blake3::of(bytes);
        if computed != *hash {
            return Err(Error::ChecksumMismatch {
                expected: hash.to_hex(),
                actual: computed.to_hex(),
            });
        }

        crate::failpoint!("blob.before_repair_link");

        let mut staged = self.stage_direct()?;
        // Bytes were just verified against `hash` above; avoid hashing a second time.
        staged.known = Some(*hash);
        staged.write(bytes)?;
        let sealed = staged.seal(&self.durability)?;
        self.link(sealed)?;

        crate::failpoint!("blob.after_repair_link");
        Ok(())
    }

    /// Remove a blob.
    ///
    /// Callers must have gone through the tombstone and grace-period rules
    /// first. Nothing here checks whether the blob is still referenced, because
    /// nothing here can know.
    pub fn remove(&self, hash: &Blake3) -> Result<bool> {
        let path = self.path_for(hash);
        match self.durability.remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Error::io(&path, e)),
        }
    }

    /// Unlink a loose blob without syncing its parent directory yet.
    ///
    /// Returns `Ok(Some(parent_dir))` if the file existed and was unlinked, or
    /// `Ok(None)` if it was already absent. Callers that remove many blobs in a
    /// batch (GC, packing) collect the unique returned directories and flush
    /// each one once through [`BlobStore::sync_dir`] before committing.
    pub(crate) fn remove_unsynced(&self, hash: &Blake3) -> Result<Option<PathBuf>> {
        let path = self.path_for(hash);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(Some(
                path.parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| self.root.clone()),
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io(&path, e)),
        }
    }

    /// Flush a blob fan-out directory to durable storage.
    pub(crate) fn sync_dir(&self, dir: &Path) -> Result<()> {
        self.durability.sync_dir(dir).map_err(|e| Error::io(dir, e))
    }

    /// Visit every well-formed blob in the store. Enumeration for the scrubber
    /// and the mark phase of GC.
    ///
    /// Entries that do not parse as blob names are skipped rather than reported;
    /// use [`BlobStore::strays`] when you care about those.
    pub fn for_each_blob<F>(&self, mut visit: F) -> Result<u64>
    where
        F: FnMut(Blake3, u64) -> Result<()>,
    {
        let mut count = 0u64;
        self.walk(|entry| {
            if let LooseEntry::Blob { hash, len, .. } = entry {
                visit(hash, len)?;
                count += 1;
            }
            Ok(())
        })?;
        Ok(count)
    }

    /// Files under `blobs/` that are not named like blobs. Always a bug or an
    /// interrupted operation from an older build; never normal.
    pub fn strays(&self) -> Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        self.walk(|entry| {
            if let LooseEntry::Stray(path) = entry {
                out.push(path);
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// Stream every entry of the loose fan-out, one directory at a time, so
    /// memory stays bounded by the widest directory rather than the store.
    ///
    /// The pack directory lives beside the fan-out and has its own format and
    /// verification; its files are neither loose blobs nor strays.
    pub fn walk<F>(&self, visit: F) -> Result<()>
    where
        F: FnMut(LooseEntry) -> Result<()>,
    {
        self.walk_from(0, visit)
    }

    /// [`BlobStore::walk`], beginning at the fan-out directory for hashes that
    /// start with `start` and wrapping around to the ones before it.
    pub(crate) fn walk_from<F>(&self, start: u8, mut visit: F) -> Result<()>
    where
        F: FnMut(LooseEntry) -> Result<()>,
    {
        let mut dirs = read_dir_sorted(&self.root)?;
        let first = self.root.join(format!("{start:02x}"));
        let split = dirs.partition_point(|dir| *dir < first);
        dirs.rotate_left(split);
        for level1 in dirs {
            if !level1.is_dir() {
                visit(LooseEntry::Stray(level1))?;
                continue;
            }
            if level1.file_name().and_then(|n| n.to_str()) == Some(PACK_DIR) {
                continue;
            }
            for level2 in read_dir_sorted(&level1)? {
                if !level2.is_dir() {
                    visit(LooseEntry::Stray(level2))?;
                    continue;
                }
                for entry in read_dir_sorted(&level2)? {
                    let hash = entry
                        .file_name()
                        .and_then(|n| n.to_str())
                        .and_then(Blake3::from_hex);
                    match hash {
                        Some(hash) => {
                            let meta = std::fs::metadata(&entry).ok();
                            let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                            let modified = meta.and_then(|m| m.modified().ok());
                            visit(LooseEntry::Blob {
                                hash,
                                len,
                                path: entry,
                                modified,
                            })?;
                        }
                        None => visit(LooseEntry::Stray(entry))?,
                    }
                }
            }
        }
        Ok(())
    }

    /// Discard everything staged under one session.
    pub fn drop_session_staging(&self, session_id: &str) -> Result<()> {
        let dir = self.staging.join(session_id);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::io(&dir, e)),
        }
    }

    /// Session directories currently present in staging. The boot sweep
    /// compares this against the session table and drops anything unclaimed.
    pub fn staging_sessions(&self) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for path in read_dir_sorted(&self.staging)? {
            if path.is_dir() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    out.push(name.to_string());
                }
            }
        }
        Ok(out)
    }
}

fn read_dir_sorted(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(Error::io(dir, e)),
    };
    for entry in entries {
        out.push(entry.map_err(|e| Error::io(dir, e))?.path());
    }
    out.sort();
    Ok(out)
}

/// Name of the pack directory inside the blob root. Not a fan-out level.
pub const PACK_DIR: &str = "packs";

/// One entry of the loose blob fan-out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LooseEntry {
    /// A file named like a blob.
    Blob {
        hash: Blake3,
        len: u64,
        path: PathBuf,
        modified: Option<std::time::SystemTime>,
    },
    /// Anything else in the fan-out.
    Stray(PathBuf),
}

/// A blob being written into staging, hashed as it streams.
pub struct StagedBlob {
    path: PathBuf,
    file: File,
    hasher: Blake3Hasher,
    len: u64,
    /// Address already computed by the caller from the same in-memory bytes
    /// being written, so they are not hashed a second time while staging.
    known: Option<Blake3>,
}

impl StagedBlob {
    fn create(path: PathBuf) -> Result<Self> {
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .map_err(|e| Error::io(&path, e))?;
        Ok(StagedBlob {
            path,
            file,
            hasher: Blake3Hasher::new(),
            len: 0,
            known: None,
        })
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.file
            .write_all(bytes)
            .map_err(|e| Error::io(&self.path, e))?;
        if self.known.is_none() {
            self.hasher.update(bytes);
        }
        self.len += bytes.len() as u64;

        crate::failpoint!("blob.after_stage_write");
        Ok(())
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Force the staged bytes to stable storage and settle on the hash.
    ///
    /// After this returns, the content is durable under a temporary name. It is
    /// not yet reachable, and nothing may be acknowledged on the strength of it
    /// until a journal commit record naming it is durable too.
    pub fn seal<D: Durability>(self, durability: &D) -> Result<SealedBlob> {
        durability
            .sync_file(&self.file)
            .map_err(|e| Error::io(&self.path, e))?;

        // Durable under a temporary name, not yet addressable.
        crate::failpoint!("blob.after_seal");

        let hash = match self.known {
            Some(hash) => hash,
            None => self.hasher.finish(),
        };
        Ok(SealedBlob {
            path: self.path,
            hash,
            len: self.len,
        })
    }

    /// Abandon a staged blob without linking it.
    pub fn discard(self) -> Result<()> {
        drop(self.file);
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::io(&self.path, e)),
        }
    }
}

/// Staged bytes that are durable and have a known hash, but are not yet part of
/// the addressable store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedBlob {
    pub path: PathBuf,
    pub hash: Blake3,
    pub len: u64,
}
