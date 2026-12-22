//! Staging upload bytes without holding the engine.
//!
//! The commit engine is a control plane: no bytes pass through it. An upload
//! takes the engine only to open a session and, at the end, to commit a
//! manifest. In between, a [`Stager`] (or a [`ChunkStager`] for one resumable
//! chunk) reads, hashes, encrypts and stores chunks on its own, so a slow
//! client delays nobody else's writes.
//!
//! Durability is unchanged: every chunk is synced into `blobs/` before a
//! commit record naming it can be appended, and nothing is acknowledged before
//! the journal fsync.
//!
//! What changes is concurrency with collection and packing. Until a durable
//! manifest (or a session chunk row) references a chunk, nothing in the index
//! protects it. So every chunk an upload writes or deduplicates against is
//! pinned in memory *before* its residency is checked; collection skips
//! pinned hashes while holding the same lock it unlinks under; and the final
//! commit re-checks, under the engine, that every chunk is still resident
//! before appending its record. Pins are process-local and never persisted:
//! after a crash nothing was acknowledged, and staged-but-unreferenced chunks
//! are ordinary aged orphans.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::blob::BlobStore;
use crate::chunk::{ChunkEngine, ChunkResidency, Chunker, WriteOutcome};
use crate::crypto::CryptoSuite;
use crate::durability::Durability;
use crate::hash::Blake3;
use crate::{Error, Result};

/// Re-check the free-space floor after this many staged bytes, so a large
/// upload cannot run the volume past the floor it was admitted under.
const SPACE_RECHECK_BYTES: u64 = 64 * 1024 * 1024;

/// Chunk hashes held by uploads in flight. Shared by the engine and every
/// stager; collection consults it.
#[derive(Debug, Default)]
pub(crate) struct ChunkPins {
    counts: Mutex<HashMap<Blake3, usize>>,
}

impl ChunkPins {
    /// Lock the pin table. Nothing panics while it is held, so a poisoned
    /// lock still guards consistent data and is recovered rather than
    /// propagated.
    pub(crate) fn lock(&self) -> MutexGuard<'_, HashMap<Blake3, usize>> {
        self.counts.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The pins one upload holds. Released when dropped, which callers arrange to
/// happen only after the referencing record is applied to the index or the
/// upload is abandoned.
#[derive(Debug)]
pub struct PinGuard {
    pins: Arc<ChunkPins>,
    hashes: Vec<Blake3>,
}

impl PinGuard {
    pub(crate) fn new(pins: Arc<ChunkPins>) -> Self {
        PinGuard {
            pins,
            hashes: Vec::new(),
        }
    }

    fn pin(&mut self, hash: Blake3) {
        *self.pins.lock().entry(hash).or_insert(0) += 1;
        self.hashes.push(hash);
    }
}

impl Drop for PinGuard {
    fn drop(&mut self) {
        let mut counts = self.pins.lock();
        for hash in &self.hashes {
            if let Some(count) = counts.get_mut(hash) {
                *count -= 1;
                if *count == 0 {
                    counts.remove(hash);
                }
            }
        }
    }
}

/// The free-space admission rule, detached from the engine.
#[derive(Debug, Clone)]
pub(crate) struct SpaceFloor {
    pub(crate) root: PathBuf,
    pub(crate) bytes: u64,
    pub(crate) fraction: f64,
}

impl SpaceFloor {
    pub(crate) fn check(&self) -> Result<()> {
        let stats = fs4::statvfs(&self.root).map_err(|e| Error::io(&self.root, e))?;
        let proportional = (stats.total_space() as f64 * self.fraction) as u64;
        let floor = self.bytes.max(proportional);
        if stats.available_space() < floor {
            return Err(Error::OutOfSpace {
                available: stats.available_space(),
                floor,
            });
        }
        Ok(())
    }
}

/// Paths and shared state a stager needs to decide residency.
#[derive(Clone)]
pub(crate) struct StagingContext {
    pub(crate) pins: Arc<ChunkPins>,
    pub(crate) index_path: PathBuf,
    pub(crate) packs_dir: PathBuf,
    pub(crate) space: SpaceFloor,
    pub(crate) reader_pool: Arc<crate::engine::ReaderPool>,
}

/// Residency for one upload: pins each chunk before it is checked, rechecks
/// free space as bytes accumulate, and verifies packed copies through a
/// pooled read-only index connection leased on first need.
struct UploadResidency<'a> {
    context: &'a StagingContext,
    guard: RefCell<&'a mut PinGuard>,
    reader: RefCell<Option<crate::engine::PooledIndexReader>>,
    unchecked_bytes: Cell<u64>,
}

impl<'a> UploadResidency<'a> {
    fn new(context: &'a StagingContext, guard: &'a mut PinGuard) -> Self {
        UploadResidency {
            context,
            guard: RefCell::new(guard),
            reader: RefCell::new(None),
            unchecked_bytes: Cell::new(0),
        }
    }
}

impl ChunkResidency for UploadResidency<'_> {
    fn admit(&self, hash: &Blake3, len: usize) -> Result<()> {
        let pending = self.unchecked_bytes.get().saturating_add(len as u64);
        if pending >= SPACE_RECHECK_BYTES {
            self.context.space.check()?;
            self.unchecked_bytes.set(0);
        } else {
            self.unchecked_bytes.set(pending);
        }
        self.guard.borrow_mut().pin(*hash);
        Ok(())
    }

    fn packed(&self, hash: &Blake3) -> Result<bool> {
        let mut reader = self.reader.borrow_mut();
        let reader = match reader.as_mut() {
            Some(reader) => reader,
            None => reader.insert(self.context.reader_pool.lease(&self.context.index_path)?),
        };
        let Some(entry) = reader.pack_entry(hash)? else {
            return Ok(false);
        };
        Ok(crate::pack::read_pack_blob(
            &self.context.packs_dir,
            &entry.pack_id,
            entry.offset,
            entry.len,
            hash,
        )
        .is_ok())
    }
}

/// Streams one object into the blob store without the engine. Obtained from
/// [`crate::engine::Engine::begin_put`]; finished by
/// [`crate::engine::Engine::commit_put`].
pub struct Stager<D: Durability, C: Chunker> {
    pub(crate) blobs: Arc<BlobStore<D>>,
    pub(crate) chunks: Arc<ChunkEngine<C>>,
    pub(crate) crypto: Option<CryptoSuite>,
    pub(crate) context: StagingContext,
    pub(crate) session_id: String,
    pub(crate) name: String,
    pub(crate) crypto_scheme: u8,
}

impl<D: Durability, C: Chunker> Stager<D, C> {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Chunk, hash, and durably store everything `reader` yields.
    ///
    /// Nothing is committed here. On error the caller abandons the session
    /// through the engine; pins taken so far are released when this returns.
    pub fn write<R: Read>(self, reader: R) -> Result<StagedUpload> {
        let mut pins = PinGuard::new(self.context.pins.clone());
        let outcome = {
            let residency = UploadResidency::new(&self.context, &mut pins);
            self.chunks.write_stream_deduplicated(
                &self.blobs,
                &self.session_id,
                reader,
                self.crypto.as_ref(),
                &residency,
            )?
        };
        Ok(StagedUpload {
            session_id: self.session_id,
            name: self.name,
            crypto_scheme: self.crypto_scheme,
            outcome,
            _pins: pins,
        })
    }
}

/// Bytes durable in the blob store and pinned, awaiting a commit record.
#[derive(Debug)]
pub struct StagedUpload {
    pub(crate) session_id: String,
    pub(crate) name: String,
    pub(crate) crypto_scheme: u8,
    pub(crate) outcome: WriteOutcome,
    pub(crate) _pins: PinGuard,
}

impl StagedUpload {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Logical (plaintext) size of the staged object.
    pub fn size(&self) -> u64 {
        self.outcome.size
    }

    pub fn content_hash(&self) -> Blake3 {
        self.outcome.content_hash
    }
}

/// Stages one chunk of a resumable session without the engine. Obtained from
/// [`crate::engine::Engine::begin_stage_chunk`]; finished by
/// [`crate::engine::Engine::record_staged_chunk`].
pub struct ChunkStager<D: Durability> {
    pub(crate) blobs: Arc<BlobStore<D>>,
    /// The session's own key decision. A session created without encryption
    /// stays plaintext even if a key is configured later, and vice versa.
    pub(crate) crypto: Option<CryptoSuite>,
    pub(crate) context: StagingContext,
    pub(crate) session_id: String,
    pub(crate) seq: u32,
    /// Plaintext bytes the session holds excluding any earlier copy of `seq`.
    pub(crate) base_size: u64,
    pub(crate) max_size: u64,
    pub(crate) max_chunk: usize,
}

impl<D: Durability> ChunkStager<D> {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Read at most one chunk from `reader` and store it durably.
    pub fn write<R: Read>(self, reader: R) -> Result<StagedChunk> {
        self.write_with_hint(reader, None)
    }

    /// Read at most one chunk from `reader`, reserving `capacity_hint` bytes up front
    /// when known (e.g. from `Content-Length`) to avoid repeated growth copies.
    pub fn write_with_hint<R: Read>(
        self,
        reader: R,
        capacity_hint: Option<usize>,
    ) -> Result<StagedChunk> {
        let initial_cap = capacity_hint
            .map(|h| h.min(self.max_chunk))
            .unwrap_or_else(|| self.max_chunk.min(64 * 1024));
        let mut plain = Vec::with_capacity(initial_cap);
        reader
            .take(self.max_chunk as u64 + 1)
            .read_to_end(&mut plain)
            .map_err(Error::Stream)?;
        if plain.len() > self.max_chunk {
            return Err(Error::SessionChunkTooLarge {
                session_id: self.session_id,
                max: self.max_chunk,
            });
        }
        let size = self.base_size.saturating_add(plain.len() as u64);
        if size > self.max_size {
            return Err(Error::ObjectTooLarge {
                size,
                max: self.max_size,
            });
        }

        let plain_len = plain.len() as u64;
        let (stored, hash) = match &self.crypto {
            Some(crypto) => crypto.encrypt_chunk(&plain)?,
            None => {
                let hash = Blake3::of(&plain);
                (plain, hash)
            }
        };
        let len = u32::try_from(stored.len())
            .map_err(|_| Error::Encode("staged chunk length exceeds u32".to_string()))?;

        let mut pins = PinGuard::new(self.context.pins.clone());
        {
            let residency = UploadResidency::new(&self.context, &mut pins);
            residency.admit(&hash, stored.len())?;
            self.blobs
                .store_chunk(&self.session_id, self.seq, &stored, hash, &|hash| {
                    residency.packed(hash)
                })?;
        }

        Ok(StagedChunk {
            session_id: self.session_id,
            seq: self.seq,
            hash,
            len,
            plain_len,
            _pins: pins,
        })
    }
}

/// One durable, pinned session chunk awaiting its session row.
#[derive(Debug)]
pub struct StagedChunk {
    pub(crate) session_id: String,
    pub(crate) seq: u32,
    pub(crate) hash: Blake3,
    pub(crate) len: u32,
    pub(crate) plain_len: u64,
    pub(crate) _pins: PinGuard,
}

impl StagedChunk {
    pub fn hash(&self) -> Blake3 {
        self.hash
    }

    pub fn plain_len(&self) -> u64 {
        self.plain_len
    }
}

/// Whether a chunk is resident right now, loose or in an indexed pack whose
/// file exists. Used at commit time under the engine; content was verified
/// when the chunk was staged and blobs are immutable.
pub(crate) fn chunk_resident<D: Durability>(
    blobs: &BlobStore<D>,
    index: &crate::index::Index,
    packs_dir: &Path,
    hash: &Blake3,
) -> Result<bool> {
    if blobs.contains(hash) {
        return Ok(true);
    }
    Ok(index
        .pack_entry(hash)?
        .is_some_and(|entry| packs_dir.join(format!("{}.pack", entry.pack_id)).is_file()))
}
