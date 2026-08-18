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

/// A blocking reader fed by an async producer.
pub struct ChannelReader {
    rx: Receiver<io::Result<Bytes>>,
    current: Bytes,
}

impl ChannelReader {
    pub fn new(rx: Receiver<io::Result<Bytes>>) -> Self {
        ChannelReader {
            rx,
            current: Bytes::new(),
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if !self.current.is_empty() {
                let n = self.current.len().min(buf.len());
                buf[..n].copy_from_slice(&self.current[..n]);
                self.current.advance(n);
                return Ok(n);
            }

            match self.rx.blocking_recv() {
                Some(Ok(chunk)) => self.current = chunk,
                // A transport failure mid-upload. The engine will abandon the
                // session; nothing was acknowledged.
                Some(Err(e)) => return Err(e),
                // Sender dropped: the body is complete.
                None => return Ok(0),
            }
        }
    }
}
