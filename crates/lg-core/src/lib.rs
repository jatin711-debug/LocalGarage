//! LocalGarage core storage engine.
//!
//! See `DESIGN.md` at the repository root for the architecture this implements.
//! The invariant every module here exists to serve:
//!
//! > An object is readable **iff** its commit record is durable in the journal
//! > **and** every chunk it references is present and verifying in the blob store.

pub mod backup;
pub mod blob;
pub mod chunk;
pub mod crypto;
pub mod durability;
pub mod engine;
pub mod error;
pub mod failpoint;
pub mod hash;
pub mod index;
pub mod journal;
pub mod pack;
pub mod scrub;
pub mod upload;

pub use crypto::{CryptoSuite, MasterKey};
pub use engine::{BlobReader, EngineReader, ReadBody, ReadPlan, ResolvedChunk};
pub use error::{Error, Result};
pub use hash::{Blake3, Blake3Hasher};
pub use index::IndexReader;

use std::fmt;

/// Log sequence number: identifies one record in the journal.
///
/// An LSN is implied by a record position, never stored in its frame. One less
/// thing that can disagree with itself.
pub type Lsn = u64;

/// Stable identity of a storage node, generated once at `init` and stamped into
/// every journal segment header.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId([u8; 16]);

impl NodeId {
    /// Placeholder identity. Only valid before `init` has run.
    pub const ZERO: NodeId = NodeId([0u8; 16]);

    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        NodeId(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "NodeId({self})")
    }
}
