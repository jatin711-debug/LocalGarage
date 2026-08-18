//! The chunk engine: splitting, hashing, and reassembly.
//!
//! Fixed 4 MiB splits, one standalone BLAKE3 per chunk. The [`Chunker`] trait
//! exists so content-defined chunking can replace the fixed strategy later
//! without touching the write path; it is not implemented in v1 because it
//! complicates range reads for a benefit nobody has measured yet.
//!
//! Objects at or below [`INLINE_MAX`] never reach the blob store at all. Their
//! bytes ride along in the commit record, which avoids spending a filesystem
//! block and an inode on a 500-byte payload. The threshold is small on purpose:
//! journal compaction copies live records forward, so every inline byte is
//! rewritten on every compaction pass.

use std::io::{ErrorKind, Read, Write};

use crate::blob::BlobStore;
use crate::durability::Durability;
use crate::hash::{Blake3, Blake3Hasher};
use crate::journal::{Body, ChunkRef, INLINE_MAX};
use crate::{Error, Result};

/// Fixed chunk size. Changing this re-chunks every object ever written, so it is
/// listed in DESIGN.md among the constants to fix before v0.1.
pub const CHUNK_SIZE: usize = 4 * 1024 * 1024;

/// How much to pull from the source stream per read.
const READ_BUFFER: usize = 256 * 1024;

/// Decides where one chunk ends and the next begins.
pub trait Chunker: Send + Sync {
    /// Largest chunk this chunker will ever emit.
    fn max_chunk_len(&self) -> usize;

    /// Length of the next chunk given the bytes buffered so far.
    ///
    /// Returns `None` when more input is needed. At end of input the chunker
    /// must consume whatever remains.
    fn next_chunk_len(&self, buffered: &[u8], at_eof: bool) -> Option<usize>;
}

/// Fixed-size splitting. Simple, seekable, and bounded in memory.
#[derive(Debug, Clone, Copy)]
pub struct FixedChunker {
    size: usize,
}

impl FixedChunker {
    pub const fn new(size: usize) -> Self {
        FixedChunker { size }
    }
}

impl Default for FixedChunker {
    fn default() -> Self {
        FixedChunker::new(CHUNK_SIZE)
    }
}

impl Chunker for FixedChunker {
    fn max_chunk_len(&self) -> usize {
        self.size
    }

    fn next_chunk_len(&self, buffered: &[u8], at_eof: bool) -> Option<usize> {
        if buffered.len() >= self.size {
            Some(self.size)
        } else if at_eof && !buffered.is_empty() {
            Some(buffered.len())
        } else {
            None
        }
    }
}

/// What a completed write produced. None of it is durable in the logical sense
/// until a commit record naming it reaches the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteOutcome {
    pub size: u64,
    /// BLAKE3 of the whole object, independent of how it was split.
    pub content_hash: Blake3,
    pub body: Body,
    /// Chunks that were not already resident. The rest deduplicated away.
    pub new_chunks: u64,
    /// Bytes this write actually added to the blob store.
    pub bytes_added: u64,
}

pub struct ChunkEngine<C: Chunker> {
    chunker: C,
    inline_max: usize,
}

impl Default for ChunkEngine<FixedChunker> {
    fn default() -> Self {
        ChunkEngine {
            chunker: FixedChunker::default(),
            inline_max: INLINE_MAX,
        }
    }
}

impl<C: Chunker> ChunkEngine<C> {
    pub fn new(chunker: C, inline_max: usize) -> Self {
        ChunkEngine {
            chunker,
            inline_max,
        }
    }

    pub fn inline_max(&self) -> usize {
        self.inline_max
    }

    /// Stream an object into the blob store.
    ///
    /// Every chunk is written to staging, fsynced, and moved into the blob store
    /// before this returns, so on success the data half of the invariant already
    /// holds. The caller still owes the object a commit record; until that record
    /// is durable the object does not exist and everything written here is
    /// garbage the collector is entitled to reclaim.
    ///
    /// Note that chunks are always written before we discover whether they were
    /// already resident. Skipping the write for a chunk we believe exists would
    /// open the classic race where the collector removes it between the check
    /// and the commit. Deduplication happens at link time instead, where it is
    /// safe.
    pub fn write_stream<D, R>(
        &self,
        store: &BlobStore<D>,
        session_id: &str,
        mut reader: R,
    ) -> Result<WriteOutcome>
    where
        D: Durability,
        R: Read,
    {
        // Probe one byte past the inline threshold. A short read here means the
        // whole object fits inline; a full read means it does not.
        let mut probe = vec![0u8; self.inline_max + 1];
        let probed = read_up_to(&mut reader, &mut probe).map_err(Error::Stream)?;

        if probed <= self.inline_max {
            probe.truncate(probed);
            return Ok(WriteOutcome {
                size: probed as u64,
                content_hash: Blake3::of(&probe),
                body: Body::Inline(probe),
                new_chunks: 0,
                bytes_added: 0,
            });
        }

        let mut buffered = probe;
        let mut hasher = Blake3Hasher::new();
        let mut chunks: Vec<ChunkRef> = Vec::new();
        let mut read_buf = vec![0u8; READ_BUFFER];
        let mut size = 0u64;
        let mut new_chunks = 0u64;
        let mut bytes_added = 0u64;
        let mut seq = 0u32;
        let mut at_eof = false;

        loop {
            while let Some(len) = self.chunker.next_chunk_len(&buffered, at_eof) {
                if len == 0 {
                    break;
                }

                let hash;
                let is_new;
                {
                    let chunk = &buffered[..len];
                    hasher.update(chunk);

                    let mut staged = store.stage(session_id, seq)?;
                    staged.write(chunk)?;
                    let sealed = store.seal(staged)?;
                    hash = sealed.hash;
                    is_new = store.link(sealed)?;
                }

                if is_new {
                    new_chunks += 1;
                    bytes_added += len as u64;
                }
                chunks.push(ChunkRef {
                    hash,
                    len: len as u32,
                });
                size += len as u64;
                seq += 1;
                buffered.drain(..len);
            }

            if at_eof {
                break;
            }

            let n = read_up_to(&mut reader, &mut read_buf).map_err(Error::Stream)?;
            if n == 0 {
                at_eof = true;
            } else {
                buffered.extend_from_slice(&read_buf[..n]);
            }
        }

        debug_assert!(
            buffered.is_empty(),
            "a chunker must consume everything at end of input"
        );

        Ok(WriteOutcome {
            size,
            content_hash: hasher.finish(),
            body: Body::Chunked(chunks),
            new_chunks,
            bytes_added,
        })
    }
}

/// Reassemble an object, verifying every chunk on the way out.
///
/// Returns the number of bytes written. A chunk that fails verification is an
/// error, never a short or corrupt response.
pub fn read_body<D, W>(store: &BlobStore<D>, body: &Body, out: &mut W) -> Result<u64>
where
    D: Durability,
    W: Write,
{
    match body {
        Body::Inline(bytes) => {
            out.write_all(bytes).map_err(Error::Stream)?;
            Ok(bytes.len() as u64)
        }
        Body::Chunked(chunks) => {
            let mut total = 0u64;
            for chunk in chunks {
                // get() verifies the blob against its own name before returning.
                let bytes = store.get(&chunk.hash)?;
                if bytes.len() as u64 != u64::from(chunk.len) {
                    // The blob is intact but the manifest disagrees about it,
                    // which means the manifest is wrong.
                    return Err(Error::ChunkLenMismatch {
                        hash: chunk.hash.to_hex(),
                        expected: u64::from(chunk.len),
                        actual: bytes.len() as u64,
                    });
                }
                out.write_all(&bytes).map_err(Error::Stream)?;
                total += bytes.len() as u64;
            }
            Ok(total)
        }
    }
}

/// Reassemble a byte range [start, end] (inclusive) of an object, verifying every covering chunk.
pub fn read_body_range<D, W>(
    store: &BlobStore<D>,
    body: &Body,
    start: u64,
    end: u64,
    out: &mut W,
) -> Result<u64>
where
    D: Durability,
    W: Write,
{
    if start > end {
        return Ok(0);
    }
    match body {
        Body::Inline(bytes) => {
            if start >= bytes.len() as u64 {
                return Ok(0);
            }
            let s = start as usize;
            let e = (end as usize + 1).min(bytes.len());
            let slice = &bytes[s..e];
            out.write_all(slice).map_err(Error::Stream)?;
            Ok(slice.len() as u64)
        }
        Body::Chunked(chunks) => {
            let mut chunk_offset = 0u64;
            let mut total_written = 0u64;
            for chunk in chunks {
                let chunk_len = u64::from(chunk.len);
                let chunk_start = chunk_offset;
                let chunk_end = chunk_offset.saturating_add(chunk_len).saturating_sub(1);
                chunk_offset += chunk_len;

                // Check overlap with [start, end]
                if chunk_end < start || chunk_start > end {
                    continue;
                }

                let bytes = store.get(&chunk.hash)?;
                if bytes.len() as u64 != chunk_len {
                    return Err(Error::ChunkLenMismatch {
                        hash: chunk.hash.to_hex(),
                        expected: chunk_len,
                        actual: bytes.len() as u64,
                    });
                }

                let s = if start > chunk_start {
                    (start - chunk_start) as usize
                } else {
                    0
                };
                let e = if end < chunk_end {
                    (end - chunk_start + 1) as usize
                } else {
                    bytes.len()
                };

                let slice = &bytes[s..e];
                out.write_all(slice).map_err(Error::Stream)?;
                total_written += slice.len() as u64;
            }
            Ok(total_written)
        }
    }
}

/// Fill `buf` as far as the reader allows. A result shorter than `buf` means the
/// reader is exhausted, which is the distinction the inline probe depends on.
fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}
