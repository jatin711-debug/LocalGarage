//! The journal: authoritative logical history.
//!
//! What exists, what it points to, and what was deleted. The blob store holds
//! the payloads and can tell you nothing about which of them matter; the index
//! is a materialized view of this and can be thrown away. This is the store
//! whose loss is unrecoverable, and it is sized and fsynced accordingly.
//!
//! The commit point of the whole system is [`JournalWriter::sync`]. Nothing may
//! be acknowledged to a client before it returns.

pub mod frame;
pub mod record;
pub mod replay;
pub mod segment;
mod writer;

pub use frame::{is_critical, FrameOutcome, FIRST_OPTIONAL_KIND, MAX_RECORD_LEN};
pub use record::{
    Annotation, Body, Checkpoint, ChunkRef, ConfigSet, ObjectCommit, ObjectDelete, ObjectId,
    ObjectPurge, ObjectRestore, QuotaUsage, Record, SecurityEvent, IDEMPOTENCY_META_KEY,
    INLINE_MAX, KIND_ANNOTATION, KIND_CHECKPOINT, KIND_CONFIG_SET, KIND_OBJECT_COMMIT,
    KIND_OBJECT_DELETE, KIND_OBJECT_PURGE, KIND_OBJECT_RESTORE, KIND_QUOTA_USAGE,
    KIND_SECURITY_EVENT, MAX_OBJECT_CHUNKS,
};
pub use replay::{
    apply_truncation, list_orphans, list_segments, replay, replay_with, ReplayOutcome,
    ReplayPolicy, SegmentInfo, Truncation, ORPHAN_EXT, TORN_EXT,
};
pub use segment::{
    parse_segment_file_name, segment_file_name, SegmentHeader, FORMAT_VERSION, SEGMENT_EXT,
    SEGMENT_HEADER_LEN,
};
pub use writer::{JournalConfig, JournalWriter};
