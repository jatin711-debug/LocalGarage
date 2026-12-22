//! Bridging an async request body into the engine's blocking `Read`.
//!
//! The storage engine is synchronous on purpose: fsync is a blocking syscall,
//! and pretending otherwise buys nothing. So an upload runs on a blocking task
//! while the async side feeds it. Buffering the whole body first would be far
//! simpler, and would also throw away streaming — the one property the write
//! path was designed around.
//!
//! The channel is bounded, so a fast client cannot outrun the disk and turn a
//! large upload into memory pressure.

use std::io::{self, Read};

use bytes::{Buf, Bytes};
use tokio::sync::mpsc::Receiver;

/// How many body chunks may sit between the network and the disk.
pub const CHANNEL_DEPTH: usize = 8;

/// Bounded depth for streaming verified 4 MiB download chunks (at most ~8 MiB buffered per download).
pub const DOWNLOAD_CHANNEL_DEPTH: usize = 2;

/// Bounded depth for coalesced upload chunks (256 KiB each, ~4 MiB max buffered per upload).
pub const UPLOAD_CHANNEL_DEPTH: usize = 16;

/// Target buffer size for coalescing small network frames before waking the blocking writer.
pub const UPLOAD_COALESCE_BYTES: usize = 256 * 1024;

/// An explicit completion marker distinguishes EOF from a cancelled producer.
pub enum UploadMessage {
    Data(Bytes),
    Error(io::Error),
    Complete,
}

/// A blocking reader fed by an async producer.
pub struct ChannelReader {
    rx: Receiver<UploadMessage>,
    current: Bytes,
    complete: bool,
}

impl ChannelReader {
    pub fn new(rx: Receiver<UploadMessage>) -> Self {
        ChannelReader {
            rx,
            current: Bytes::new(),
            complete: false,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.complete {
            return Ok(0);
        }
        loop {
            if !self.current.is_empty() {
                let n = self.current.len().min(buf.len());
                buf[..n].copy_from_slice(&self.current[..n]);
                self.current.advance(n);
                return Ok(n);
            }

            match self.rx.blocking_recv() {
                Some(UploadMessage::Data(chunk)) => self.current = chunk,
                // A transport failure mid-upload. The engine will abandon the
                // session; nothing was acknowledged.
                Some(UploadMessage::Error(e)) => return Err(e),
                Some(UploadMessage::Complete) => {
                    self.complete = true;
                    return Ok(0);
                }
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "upload producer ended before completing the body",
                    ))
                }
            }
        }
    }
}
