//! Sending objects to clients of any speed in a fixed amount of memory.
//!
//! Nothing may reach a client before the whole chunk it belongs to has been
//! verified, so a download needs a chunk in memory, up to 4 MiB. What it must
//! not do is keep one while the client is not reading: a browser with a paused
//! video stops for hours, and five hundred stalled downloads used to hold 8 GB
//! and a thread each.
//!
//! Downloads share [`BUFFERS`] chunks. A client that stops reading gives its
//! chunk back, after [`IDLE`] or as soon as another one waits for it; when it
//! goes on, the chunk is read and verified again. It is never disconnected for
//! being slow.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use bytes::Bytes;
use lg_core::engine::{BlobReader, ReadBody, ReadPlan, ResolvedChunk};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;

use crate::api_error::ApiError;

/// Chunks held for downloads at once, over all clients: at most 128 MiB.
const BUFFERS: usize = 32;
/// What is handed to the connection at a time. Copied out of the chunk, so that
/// a piece waiting in a send buffer does not keep the whole chunk alive.
const PIECE: usize = 64 * 1024;
/// How many pieces may wait for the connection. Also how many are sent each
/// time a chunk has to be read again for a slow client.
const PIECES_AHEAD: usize = 4;
/// How long a client may leave a chunk untouched before it is given back.
const IDLE: Duration = Duration::from_secs(3);
/// The same while another download is waiting for a buffer.
const IDLE_WHEN_BUSY: Duration = Duration::from_millis(100);
/// How long a new download waits for a buffer.
const BUFFER_WAIT: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub struct Downloads {
    buffers: Arc<Semaphore>,
    /// Downloads waiting for a buffer.
    waiting: Arc<AtomicUsize>,
}

impl Default for Downloads {
    fn default() -> Self {
        Downloads {
            buffers: Arc::new(Semaphore::new(BUFFERS)),
            waiting: Arc::default(),
        }
    }
}

/// A verified chunk and the buffer it counts as.
struct Loaded {
    bytes: Vec<u8>,
    _buffer: OwnedSemaphorePermit,
}

/// The bytes to send from one chunk.
struct Part {
    chunk: ResolvedChunk,
    from: usize,
    to: usize,
}

struct Source {
    reader: BlobReader,
    plan: ReadPlan,
}

impl Source {
    /// The parts of the chunks that make up bytes `start..=end`.
    fn parts(&self, start: u64, end: u64) -> Vec<Part> {
        let ReadBody::Chunked(chunks) = &self.plan.body else {
            return Vec::new();
        };
        let mut parts = Vec::new();
        let mut offset = 0u64;
        for chunk in chunks {
            let len = self.plan.plain_len(chunk);
            let from = start.saturating_sub(offset).min(len);
            let to = (end + 1).saturating_sub(offset).min(len);
            if from < to {
                parts.push(Part {
                    chunk: chunk.clone(),
                    from: from as usize,
                    to: to as usize,
                });
            }
            offset += len;
        }
        parts
    }

    fn load(
        self: &Arc<Self>,
        chunk: &ResolvedChunk,
        buffer: OwnedSemaphorePermit,
    ) -> JoinHandle<lg_core::Result<Loaded>> {
        let (source, chunk) = (self.clone(), chunk.clone());
        tokio::task::spawn_blocking(move || {
            Ok(Loaded {
                bytes: source.reader.plain_chunk(&source.plan, &chunk)?,
                _buffer: buffer,
            })
        })
    }
}

impl Downloads {
    /// Bytes `start..=end` of a chunked object as a response body.
    ///
    /// The first chunk is read before this returns, so an object that is
    /// damaged there is answered with an error and not with a `200` that breaks
    /// off. Damage further in can only end the body early: the client sees less
    /// than `Content-Length`.
    pub async fn body(
        &self,
        reader: BlobReader,
        plan: ReadPlan,
        start: u64,
        end: u64,
    ) -> Result<Body, ApiError> {
        let source = Arc::new(Source { reader, plan });
        let parts = source.parts(start, end);
        let Some(first) = parts.first() else {
            return Ok(Body::empty());
        };
        let buffer = tokio::time::timeout(BUFFER_WAIT, self.buffer())
            .await
            .map_err(|_| ApiError::busy("too many downloads at once"))?
            .map_err(|_| ApiError::engine_unusable())?;
        let first = source
            .load(&first.chunk, buffer)
            .await
            .map_err(|_| ApiError::engine_unusable())??;

        let (tx, rx) = mpsc::channel(PIECES_AHEAD);
        let downloads = self.clone();
        tokio::spawn(async move {
            if let Err(error) = downloads.send(&source, &parts, first, &tx).await {
                let _ = tx.send(Err(error)).await;
            }
        });
        Ok(Body::from_stream(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        ))
    }

    async fn buffer(&self) -> io::Result<OwnedSemaphorePermit> {
        struct Waiting<'a>(&'a AtomicUsize);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        if let Ok(buffer) = self.buffers.clone().try_acquire_owned() {
            return Ok(buffer);
        }
        self.waiting.fetch_add(1, Ordering::Relaxed);
        let _waiting = Waiting(&self.waiting);
        let buffer = self.buffers.clone().acquire_owned().await;
        buffer.map_err(io::Error::other)
    }

    /// Wait until the client has room for another piece, or is gone. `false` if
    /// that takes longer than its chunk should be kept for it.
    async fn has_room(&self, tx: &mpsc::Sender<io::Result<Bytes>>) -> bool {
        let since = Instant::now();
        while tokio::time::timeout(IDLE_WHEN_BUSY, tx.reserve())
            .await
            .is_err()
        {
            if since.elapsed() >= IDLE || self.waiting.load(Ordering::Relaxed) > 0 {
                return false;
            }
        }
        true
    }

    /// Returns early, without an error, once the client is gone.
    async fn send(
        &self,
        source: &Arc<Source>,
        parts: &[Part],
        first: Loaded,
        tx: &mpsc::Sender<io::Result<Bytes>>,
    ) -> io::Result<()> {
        let mut held = Some(first);
        let mut ahead: Option<JoinHandle<lg_core::Result<Loaded>>> = None;
        for (index, part) in parts.iter().enumerate() {
            if let Some(ahead) = ahead.take() {
                held = Some(loaded(ahead).await?);
            }
            let mut at = part.from;
            while at < part.to {
                if !self.has_room(tx).await {
                    // Gives both buffers back; a chunk still being read does so
                    // when it is done.
                    held = None;
                    ahead = None;
                    if tx.reserve_many(PIECES_AHEAD).await.is_err() {
                        return Ok(());
                    }
                }
                let chunk = match held.take() {
                    Some(chunk) => chunk,
                    None => {
                        let buffer = tokio::select! {
                            buffer = self.buffer() => buffer?,
                            _ = tx.closed() => return Ok(()),
                        };
                        loaded(source.load(&part.chunk, buffer)).await?
                    }
                };
                // Read the next chunk while this one is being sent, unless
                // somebody else could use the buffer.
                if let (None, Some(next)) = (&ahead, parts.get(index + 1)) {
                    if let Ok(buffer) = self.buffers.clone().try_acquire_owned() {
                        ahead = Some(source.load(&next.chunk, buffer));
                    }
                }
                let to = part.to.min(at + PIECE);
                let piece = chunk
                    .bytes
                    .get(at..to)
                    .ok_or_else(|| io::Error::other("chunk is shorter than its manifest says"))?;
                if tx.send(Ok(Bytes::copy_from_slice(piece))).await.is_err() {
                    return Ok(());
                }
                at = to;
                held = Some(chunk);
            }
            held = None;
        }
        Ok(())
    }
}

async fn loaded(load: JoinHandle<lg_core::Result<Loaded>>) -> io::Result<Loaded> {
    load.await
        .map_err(io::Error::other)?
        .map_err(|error| io::Error::other(error.to_string()))
}
