use std::path::{Path, PathBuf};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{path} is not a LocalGarage journal segment")]
    BadMagic { path: PathBuf },

    #[error("{path} has journal format version {found}, this build understands {supported}")]
    UnsupportedFormat {
        path: PathBuf,
        found: u16,
        supported: u16,
    },

    #[error("{path} has a corrupt segment header")]
    CorruptSegmentHeader { path: PathBuf },

    #[error(
        "{path} was written by node {found}, but this data directory belongs to node {expected}"
    )]
    ForeignSegment {
        path: PathBuf,
        found: String,
        expected: String,
    },

    #[error("record of {len} bytes exceeds the {max} byte journal record cap")]
    RecordTooLarge { len: usize, max: usize },

    #[error("unknown critical record kind {kind} at lsn {lsn}: this journal was written by a newer build")]
    UnknownCriticalKind { kind: u8, lsn: u64 },

    #[error("could not decode record at lsn {lsn}: {reason}")]
    Decode { lsn: u64, reason: String },

    #[error("could not encode record: {0}")]
    Encode(String),

    /// A caller-supplied value was refused before anything was written: a
    /// password too short, a malformed name, an unknown role.
    #[error("{0}")]
    InvalidInput(String),

    /// A named account, token or similar record does not exist. Objects are
    /// reported as `None`, not with this.
    #[error("{0}")]
    NotFound(String),

    #[error("inline body of {len} bytes exceeds the {max} byte inline threshold")]
    InlineTooLarge { len: usize, max: usize },

    #[error("blob {hash} is missing")]
    BlobMissing { hash: String },

    #[error("blob at {path} does not match its own name: expected {expected}, computed {actual}")]
    BlobCorrupt {
        path: PathBuf,
        expected: String,
        actual: String,
    },

    #[error("checksum mismatch: expected {expected}, computed {actual}")]
    ChecksumMismatch { expected: String, actual: String },

    #[error("lsn sequence gap during replication: expected {expected}, got {got}")]
    LsnGap { expected: u64, got: u64 },

    #[error("replication history before lsn {floor} is unavailable (requested {requested})")]
    HistoryUnavailable { requested: u64, floor: u64 },

    /// A replicated record at an LSN this node already holds does not match
    /// the local record there, or the local record can no longer be read to
    /// compare. Either way the two nodes cannot be shown to share history.
    #[error("replicated record at lsn {lsn} cannot be matched to local history: {reason}")]
    ReplicationDiverged { lsn: u64, reason: &'static str },

    #[error("upload session {session_id} chunk exceeds {max} bytes")]
    SessionChunkTooLarge { session_id: String, max: usize },

    #[error("object size {size} exceeds the {max} byte upload limit")]
    ObjectTooLarge { size: u64, max: u64 },

    /// The commit record lists every chunk and must fit in one journal record.
    #[error("an object can have at most {max} chunks; upload it in larger ones")]
    TooManyChunks { max: u32 },

    #[error("error on the object stream: {0}")]
    Stream(#[source] std::io::Error),

    #[error("cryptographic operation failed: {0}")]
    Crypto(String),

    #[error("decryption failed: incorrect passphrase or corrupted ciphertext")]
    WrongKey,

    #[error("encryption key is required to decrypt this object")]
    KeyRequired,

    /// The vault records an encryption key and none was given. Nothing was
    /// written: new data would have been stored in the clear.
    #[error("this vault is encrypted and was started without its key; start it with the original passphrase or key file")]
    VaultLocked,

    /// The key given is not the one the vault was encrypted with. Nothing was
    /// written: new data would have been unreadable with the right key.
    #[error("the passphrase or key does not match the one this vault was encrypted with")]
    VaultKeyMismatch,

    #[error("manifest names chunk {hash} as {expected} bytes but the stored blob is {actual}")]
    ChunkLenMismatch {
        hash: String,
        expected: u64,
        actual: u64,
    },

    #[error("index at {path} belongs to node {found}, this data directory belongs to {expected}")]
    ForeignIndex {
        path: PathBuf,
        found: String,
        expected: String,
    },

    #[error("index holds a value it cannot have written: {detail}")]
    IndexCorrupt { detail: String },

    #[error("index database error: {0}")]
    Db(#[from] rusqlite::Error),

    #[error("{root} is not a LocalGarage data directory; run init first")]
    NotInitialized { root: PathBuf },

    #[error("{root} is already a LocalGarage data directory")]
    AlreadyInitialized { root: PathBuf },

    /// `init` found the directory on a filesystem the engine cannot keep its
    /// durability promises on. Nothing was written.
    #[error("refusing to initialize {root}: it is on {fs_type}, {reason}")]
    UnsuitableFilesystem {
        root: PathBuf,
        fs_type: String,
        reason: &'static str,
    },

    #[error("{path} could not be read as a node identity")]
    BadNodeFile { path: PathBuf },

    #[error("another process holds {path}; only one daemon may own a data directory")]
    DataDirLocked { path: PathBuf },

    #[error("refusing to write: {available} bytes free, floor is {floor}")]
    OutOfSpace { available: u64, floor: u64 },

    #[error("{key} is reserved and may not be set by a caller")]
    ReservedMetaKey { key: String },

    #[error("committed at lsn {lsn}, but the index could not be updated: {source}. The write is durable; the next write or a restart replays it into the index")]
    IndexBehind {
        lsn: u64,
        #[source]
        source: Box<Error>,
    },

    #[error("index cursor {index_next} differs from journal cursor {journal_next}, and the index could not catch up from the journal. This operation was not committed")]
    IndexStale { index_next: u64, journal_next: u64 },

    /// The index was asked to apply a record that does not follow its cursor.
    /// Applying it would move the cursor past records that were never
    /// materialized, and no later replay would revisit them.
    #[error("the index has applied up to lsn {cursor} but was given lsn {lsn}; the records in between were never materialized")]
    IndexGap { cursor: u64, lsn: u64 },

    #[error("the index has applied history up to lsn {index_next} but the journal ends at {journal_next}; durable history is missing from the journal. Nothing was changed. Restore the journal from a backup, or accept the shorter journal with `rebuild-index --salvage-journal`")]
    IndexAhead { index_next: u64, journal_next: u64 },

    #[error("the journal writer stopped after an I/O failure ({detail}); nothing further can be committed until the data directory is reopened")]
    JournalUnusable { detail: String },

    #[error("chunk {hash} staged for this upload was collected before it could be committed; retry the upload")]
    StagedChunkVanished { hash: String },

    #[error("{operation} is deferred while a backup or scrub reads the data directory")]
    MaintenanceHeld { operation: &'static str },

    /// Journal history was set aside by a salvage or a repair. The payloads it
    /// names are unreferenced by what is left, so a collection would delete
    /// the only copies a later recovery could use.
    #[error("garbage collection is off while {} journal file(s) that may hold acknowledged history are set aside in {}: collecting now would delete payloads they name. Recover from them, then move the *.orphan files out of the data directory", .files.len(), .dir.display())]
    JournalSetAside { dir: PathBuf, files: Vec<PathBuf> },

    /// A scrub was asked to stop before it finished. Nothing was changed, and
    /// nothing can be concluded from the part that was read.
    #[error("the scrub was stopped before it finished")]
    ScrubStopped,

    #[error("{operation} cannot run inside a group commit")]
    InsideGroup { operation: &'static str },

    #[error("could not obtain randomness: {detail}")]
    Entropy { detail: String },

    #[error("upload session {session_id} not found")]
    SessionNotFound { session_id: String },

    #[error("upload session {session_id} has invalid chunk sequence: {detail}")]
    InvalidSessionSequence { session_id: String, detail: String },

    /// A backup lacks payloads that objects in it need, because the source had
    /// already lost them. Nothing was published or restored.
    #[error("the backup would not hold every file intact: {damage}. Scrub the vault and upload those files again, or accept the loss explicitly")]
    BackupDamaged {
        damage: Box<crate::backup::PayloadDamage>,
    },

    #[error(transparent)]
    Journal(#[from] JournalIntegrity),
}

impl Error {
    /// Attach a path to an io failure.
    ///
    /// Public because `Error::Io` is already constructible by anyone: the helper
    /// exposes nothing the struct variant does not, and callers outside the
    /// crate (the crash harness, in particular) need to report io failures in
    /// the same shape.
    pub fn io(path: impl AsRef<Path>, source: std::io::Error) -> Self {
        Error::Io {
            path: path.as_ref().to_path_buf(),
            source,
        }
    }
}

/// Errors that mean the journal on disk is not a journal we can trust.
///
/// These are deliberately loud. A gap in the LSN sequence means a segment was
/// removed by something outside this process, which is data loss, not a
/// recoverable tail.
#[derive(Debug, thiserror::Error)]
pub enum JournalIntegrity {
    #[error(
        "journal gap: {path} starts at lsn {found} but the previous segment ended at {expected}"
    )]
    Gap {
        path: PathBuf,
        expected: u64,
        found: u64,
    },

    #[error(
        "{path} is damaged at byte {offset} ({reason}) and {later_segments} later segment(s) hold acknowledged history; refusing to truncate. Restore the journal from a backup, or keep only the history before the damage with `rebuild-index --salvage-journal`"
    )]
    DamagedHistory {
        path: PathBuf,
        offset: u64,
        reason: &'static str,
        later_segments: usize,
    },

    /// The newest segment is damaged at a record the index has already
    /// applied. The index only applies synced records, so this is not a torn
    /// append: acknowledged history has rotted. Nothing on disk was changed.
    #[error(
        "{path} is damaged at byte {offset} ({reason}): lsn {lsn} can no longer be read, but the index applied history up to {index_next}, so acknowledged writes would be lost. Nothing was changed. Restore the journal from a backup, or keep only the history before the damage with `rebuild-index --salvage-journal`"
    )]
    DamagedTail {
        path: PathBuf,
        offset: u64,
        reason: &'static str,
        lsn: u64,
        index_next: u64,
    },

    #[error("{path} is named for lsn {name_lsn} but its header says {header_lsn}")]
    LsnMismatch {
        path: PathBuf,
        name_lsn: u64,
        header_lsn: u64,
    },
}
