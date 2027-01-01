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
use crate::journal::{Body, ChunkRef, INLINE_MAX, MAX_OBJECT_CHUNKS};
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

/// What a chunked write needs to know beyond the loose blob store.
pub trait ChunkResidency {
    /// Called with each chunk's address before its residency is checked, so
    /// the caller can protect it from collection until a manifest references
    /// it, or refuse to continue (for example when space runs low).
    fn admit(&self, hash: &Blake3, len: usize) -> Result<()>;

    /// Whether a copy verified against `hash` exists outside the loose store.
    fn packed(&self, hash: &Blake3) -> Result<bool>;
}

/// Residency with no packed copies and nothing to protect: the caller holds
/// whatever excludes collection for the duration of the write.
pub struct LooseOnly;

impl ChunkResidency for LooseOnly {
    fn admit(&self, _hash: &Blake3, _len: usize) -> Result<()> {
        Ok(())
    }

    fn packed(&self, _hash: &Blake3) -> Result<bool> {
        Ok(false)
    }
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
        reader: R,
    ) -> Result<WriteOutcome>
    where
        D: Durability,
        R: Read,
    {
        self.write_stream_with_crypto(store, session_id, reader, None)
    }

    /// Stream an object into the blob store with optional at-rest ChaCha20-Poly1305 encryption.
    pub fn write_stream_with_crypto<D, R>(
        &self,
        store: &BlobStore<D>,
        session_id: &str,
        reader: R,
        crypto: Option<&crate::crypto::CryptoSuite>,
    ) -> Result<WriteOutcome>
    where
        D: Durability,
        R: Read,
    {
        self.write_stream_deduplicated(store, session_id, reader, crypto, &LooseOnly)
    }

    /// [`Self::write_stream_with_crypto`], consulting `residency` for every
    /// chunk: it admits the chunk before its residency is checked and may
    /// report verified copies outside the loose store.
    pub fn write_stream_deduplicated<D, R>(
        &self,
        store: &BlobStore<D>,
        session_id: &str,
        mut reader: R,
        crypto: Option<&crate::crypto::CryptoSuite>,
        residency: &dyn ChunkResidency,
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
            let content_hash = Blake3::of(&probe);
            let body = if let Some(c) = crypto {
                let cipher_payload = c.encrypt_inline(&probe)?;
                Body::Inline(cipher_payload)
            } else {
                Body::Inline(probe)
            };

            return Ok(WriteOutcome {
                size: probed as u64,
                content_hash,
                body,
                new_chunks: 0,
                bytes_added: 0,
            });
        }

        let mut buffered = probe;
        // Reserve one full chunk up front so the streaming buffer doesn't
        // repeatedly reallocate and copy while filling the first 4 MiB chunk.
        buffered.reserve(CHUNK_SIZE.saturating_sub(buffered.len()));
        let mut offset = 0usize;
        let mut hasher = Blake3Hasher::new();
        let mut chunks: Vec<ChunkRef> = Vec::new();
        let mut read_buf = vec![0u8; READ_BUFFER];
        let mut size = 0u64;
        let mut new_chunks = 0u64;
        let mut bytes_added = 0u64;
        let mut seq = 0u32;
        let mut at_eof = false;

        loop {
            while let Some(len) = self.chunker.next_chunk_len(&buffered[offset..], at_eof) {
                if len == 0 {
                    break;
                }
                if seq >= MAX_OBJECT_CHUNKS {
                    return Err(Error::TooManyChunks {
                        max: MAX_OBJECT_CHUNKS,
                    });
                }

                let hash;
                let is_new;
                let chunk_len;
                {
                    let chunk = &buffered[offset..offset + len];

                    // Address the stored payload from the in-memory bytes
                    // first, so a verified resident skips the write and fsync.
                    let packed = |hash: &Blake3| residency.packed(hash);
                    if let Some(c) = crypto {
                        hasher.update(chunk);
                        let (cipher_payload, cipher_hash) = c.encrypt_chunk(chunk)?;
                        chunk_len = cipher_payload.len() as u32;
                        hash = cipher_hash;
                        residency.admit(&hash, cipher_payload.len())?;
                        is_new = store.store_chunk(
                            session_id,
                            seq,
                            &cipher_payload,
                            cipher_hash,
                            &packed,
                        )?;
                    } else {
                        // Stripe object and chunk hashers in 64 KiB slices so
                        // both passes stay resident in L1/L2 cache.
                        let mut chunk_hasher = Blake3Hasher::new();
                        for stripe in chunk.chunks(64 * 1024) {
                            hasher.update(stripe);
                            chunk_hasher.update(stripe);
                        }
                        chunk_len = len as u32;
                        hash = chunk_hasher.finish();
                        residency.admit(&hash, len)?;
                        is_new = store.store_chunk(session_id, seq, chunk, hash, &packed)?;
                    }
                }

                if is_new {
                    new_chunks += 1;
                    bytes_added += u64::from(chunk_len);
                }
                chunks.push(ChunkRef {
                    hash,
                    len: chunk_len,
                });
                size += len as u64;
                seq += 1;
                offset += len;
            }

            if at_eof {
                break;
            }

            if offset > 0 {
                buffered.copy_within(offset.., 0);
                let remaining = buffered.len() - offset;
                buffered.truncate(remaining);
                offset = 0;
            }

            let n = read_up_to(&mut reader, &mut read_buf).map_err(Error::Stream)?;
            if n == 0 {
                at_eof = true;
            } else {
                buffered.extend_from_slice(&read_buf[..n]);
            }
        }

        debug_assert!(
            buffered.len() == offset,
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
pub fn read_body<D, W>(store: &BlobStore<D>, body: &Body, out: &mut W) -> Result<u64>
where
    D: Durability,
    W: Write,
{
    read_body_with_crypto(store, body, out, None)
}

/// Reassemble an object with optional decryption.
pub fn read_body_with_crypto<D, W>(
    store: &BlobStore<D>,
    body: &Body,
    out: &mut W,
    crypto: Option<&crate::crypto::CryptoSuite>,
) -> Result<u64>
where
    D: Durability,
    W: Write,
{
    match body {
        Body::Inline(bytes) => {
            if let Some(c) = crypto {
                let decrypted = c.decrypt_inline(bytes)?;
                out.write_all(&decrypted).map_err(Error::Stream)?;
                Ok(decrypted.len() as u64)
            } else {
                out.write_all(bytes).map_err(Error::Stream)?;
                Ok(bytes.len() as u64)
            }
        }
        Body::Chunked(chunks) => {
            let mut total = 0u64;
            for chunk in chunks {
                // get() verifies the blob against its own name before returning.
                let bytes = store.get(&chunk.hash)?;
                if bytes.len() as u64 != u64::from(chunk.len) {
                    return Err(Error::ChunkLenMismatch {
                        hash: chunk.hash.to_hex(),
                        expected: u64::from(chunk.len),
                        actual: bytes.len() as u64,
                    });
                }
                if let Some(c) = crypto {
                    let decrypted = c.decrypt_chunk_in_place(bytes)?;
                    out.write_all(&decrypted).map_err(Error::Stream)?;
                    total += decrypted.len() as u64;
                } else {
                    out.write_all(&bytes).map_err(Error::Stream)?;
                    total += bytes.len() as u64;
                }
            }
            Ok(total)
        }
    }
}

/// Reassemble a byte range [start, end] (inclusive) of an object.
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
    read_body_range_with_crypto(store, body, start, end, out, None)
}

/// Reassemble a byte range [start, end] (inclusive) of an object with optional decryption.
pub fn read_body_range_with_crypto<D, W>(
    store: &BlobStore<D>,
    body: &Body,
    start: u64,
    end: u64,
    out: &mut W,
    crypto: Option<&crate::crypto::CryptoSuite>,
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
            let owned;
            let plain_bytes: &[u8] = if let Some(c) = crypto {
                owned = c.decrypt_inline(bytes)?;
                &owned
            } else {
                bytes
            };

            if start >= plain_bytes.len() as u64 {
                return Ok(0);
            }
            let s = start as usize;
            let e = (end as usize + 1).min(plain_bytes.len());
            let slice = &plain_bytes[s..e];
            out.write_all(slice).map_err(Error::Stream)?;
            Ok(slice.len() as u64)
        }
        Body::Chunked(chunks) => {
            let mut offset = 0u64;
            let mut total_written = 0u64;
            let overhead = if crypto.is_some() {
                crate::crypto::CRYPTO_OVERHEAD as u64
            } else {
                0
            };

            for chunk in chunks {
                let expected_plain_len = u64::from(chunk.len).saturating_sub(overhead);
                let chunk_start = offset;
                let chunk_end = offset + expected_plain_len.saturating_sub(1);
                offset += expected_plain_len;

                if expected_plain_len == 0 || chunk_end < start {
                    continue;
                }
                if chunk_start > end {
                    break;
                }

                let bytes = store.get(&chunk.hash)?;
                if bytes.len() as u64 != u64::from(chunk.len) {
                    return Err(Error::ChunkLenMismatch {
                        hash: chunk.hash.to_hex(),
                        expected: u64::from(chunk.len),
                        actual: bytes.len() as u64,
                    });
                }

                let plain_bytes = if let Some(c) = crypto {
                    c.decrypt_chunk_in_place(bytes)?
                } else {
                    bytes
                };

                let s = if start > chunk_start {
                    (start - chunk_start) as usize
                } else {
                    0
                };
                let e = if end < chunk_end {
                    (end - chunk_start + 1) as usize
                } else {
                    plain_bytes.len()
                };

                let slice = &plain_bytes[s..e];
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{CryptoSuite, MasterKey};
    use crate::durability::PlatformDurability;
    use tempfile::tempdir;

    #[test]
    fn test_encrypted_inline_streaming_round_trip() {
        let dir = tempdir().unwrap();
        let staging = dir.path().join("staging");
        let store = BlobStore::open(dir.path(), &staging, PlatformDurability).unwrap();
        let engine = ChunkEngine::default();
        let key = MasterKey::from_passphrase("inline-secret", None).unwrap();
        let crypto = CryptoSuite::new(key);

        let data = b"Small inline secret payload under 4KB";
        let outcome = engine
            .write_stream_with_crypto(&store, "session-1", &data[..], Some(&crypto))
            .unwrap();

        assert_eq!(outcome.size, data.len() as u64);
        assert!(matches!(outcome.body, Body::Inline(_)));

        let mut out = Vec::new();
        let read_len =
            read_body_with_crypto(&store, &outcome.body, &mut out, Some(&crypto)).unwrap();
        assert_eq!(read_len, data.len() as u64);
        assert_eq!(&out[..], &data[..]);
    }

    #[test]
    fn test_encrypted_chunk_streaming_round_trip() {
        let dir = tempdir().unwrap();
        let staging = dir.path().join("staging");
        let store = BlobStore::open(dir.path(), &staging, PlatformDurability).unwrap();
        let engine = ChunkEngine::new(FixedChunker::new(1024), 64);
        let key = MasterKey::from_passphrase("chunked-secret", None).unwrap();
        let crypto = CryptoSuite::new(key);

        let data = vec![42u8; 5000];
        let outcome = engine
            .write_stream_with_crypto(&store, "session-2", &data[..], Some(&crypto))
            .unwrap();

        assert_eq!(outcome.size, 5000);
        assert!(matches!(outcome.body, Body::Chunked(_)));

        let mut out = Vec::new();
        let read_len =
            read_body_with_crypto(&store, &outcome.body, &mut out, Some(&crypto)).unwrap();
        assert_eq!(read_len, 5000);
        assert_eq!(out, data);

        // Test ranged read on encrypted chunks
        let mut range_out = Vec::new();
        let range_len = read_body_range_with_crypto(
            &store,
            &outcome.body,
            500,
            1499,
            &mut range_out,
            Some(&crypto),
        )
        .unwrap();
        assert_eq!(range_len, 1000);
        assert_eq!(&range_out[..], &data[500..=1499]);
    }
}
