//! The commit engine: where the invariant is enforced end to end.
//!
//! Everything below this module knows how to do one job well and knows nothing
//! about ordering. This module owns the ordering, and the ordering is the
//! product:
//!
//! ```text
//! session opened            index.db  (node-local, never journaled)
//! stream, split, hash       chunk engine
//! chunks fsynced            staging/
//! chunks linked into place  blobs/
//! ══ journal append + fsync ══ COMMIT POINT ══
//! success returned to the caller
//! index applied                             index.db
//! ```
//!
//! Above the commit point, a crash leaves only garbage: orphan staging
//! directories and unreferenced blobs, with no caller having been told anything
//! succeeded. Below it, a crash leaves the index merely behind the journal,
//! which replay repairs on the next open.
//!
//! No bytes pass through this module. It moves no data; it only decides when
//! data becomes durable and visible.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::blob::{BlobStore, Verification};
use crate::chunk::{ChunkEngine, Chunker, FixedChunker};
use crate::crypto::CryptoSuite;
use crate::durability::Durability;
use crate::hash::Blake3;
use crate::index::{
    DeadFaces, Face, FaceMatch, FaceStats, Index, IndexStats, ListCursor, Listed, ObjectVersion,
    OldVersion, PersonPhotos, Session,
};
use crate::journal::{
    Body, Checkpoint, ConfigSet, JournalConfig, JournalWriter, ObjectCommit, ObjectDelete,
    ObjectId, ObjectPurge, ObjectRestore, Record, ReplayOutcome, SecurityEvent,
    IDEMPOTENCY_META_KEY, MAX_OBJECT_CHUNKS,
};
pub use crate::scrub::{Pace, ScrubReport, Scrubber};
use crate::upload::{
    ChunkPins, ChunkStager, SpaceFloor, StagedChunk, StagedUpload, Stager, StagingContext,
};
use crate::{Error, Lsn, NodeId, Result};

/// Records materialized per index transaction during replay.
const REPLAY_BATCH: usize = 1024;

/// Where everything lives under the data directory.
#[derive(Debug, Clone)]
pub struct Layout {
    root: PathBuf,
}

impl Layout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Layout { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn journal(&self) -> PathBuf {
        self.root.join("journal")
    }

    pub fn blobs(&self) -> PathBuf {
        self.root.join("blobs")
    }

    pub fn packs(&self) -> PathBuf {
        // The loose walker skips this directory by the same name.
        self.blobs().join(crate::blob::PACK_DIR)
    }

    /// Staging must share a filesystem with blobs: the write path ends in a
    /// rename between them, and a cross-device rename is not a rename.
    pub fn staging(&self) -> PathBuf {
        self.root.join("staging")
    }

    pub fn index(&self) -> PathBuf {
        self.root.join("index.db")
    }

    pub fn lock(&self) -> PathBuf {
        self.root.join("LOCK")
    }

    pub fn node_file(&self) -> PathBuf {
        self.root.join("node_id")
    }

    pub fn salt_file(&self) -> PathBuf {
        self.root.join("SALT")
    }

    pub fn load_salt(&self) -> Result<Option<Vec<u8>>> {
        let path = self.salt_file();
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io(&path, e)),
        }
    }
}

/// Deleted objects remain recoverable for this long. GC and automatic purge
/// must not use a shorter window.
pub const TRASH_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// How long a version stays restorable after another one replaced it. The same
/// as for Trash: overwriting a file by mistake is no rarer than deleting it.
pub const OLD_VERSION_RETENTION: Duration = TRASH_RETENTION;

/// Most versions one purge commits. What is left is for the next call, so a
/// large backlog does not keep everyone else waiting for the engine.
const PURGE_BATCH: usize = 2048;

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub journal: JournalConfig,
    /// Upload sessions untouched for longer than this are swept at open.
    pub session_ttl: Duration,
    /// How long a released chunk sits tombstoned before it may be collected.
    /// The default equals the 30-day trash retention window. Retained Trash
    /// manifests and active sessions protect their chunks even after this
    /// grace period expires.
    pub gc_grace: Duration,
    /// Absolute free-space floor. Writes are refused below it.
    pub free_bytes_floor: u64,
    /// Proportional free-space floor, whichever is larger.
    pub free_fraction_floor: f64,
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            journal: JournalConfig::default(),
            session_ttl: Duration::from_secs(24 * 60 * 60),
            gc_grace: TRASH_RETENTION,
            free_bytes_floor: 1024 * 1024 * 1024,
            free_fraction_floor: 0.02,
        }
    }
}

/// What opening the data directory had to put right.
#[derive(Debug, Clone)]
pub struct Recovery {
    pub journal: ReplayOutcome,
    /// The index was older than the oldest retained journal record and was
    /// rebuilt from the journal. In-flight upload sessions were dropped.
    pub index_rebuilt: bool,
    pub records_applied: u64,
    pub sessions_swept: u64,
    pub staging_swept: u64,
    pub index_check: String,
    /// Damaged regions found while recovering pack locations at open. Intact
    /// entries around them were still indexed.
    pub pack_damage: Vec<crate::pack::PackDamage>,
}

impl Recovery {
    /// True when the previous run did not shut down cleanly.
    pub fn was_dirty(&self) -> bool {
        self.journal.truncation.is_some()
            || self.records_applied > 0
            || self.sessions_swept > 0
            || self.staging_swept > 0
            || self.index_rebuilt
    }
}

/// A durable object version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed {
    pub object_id: ObjectId,
    pub name: String,
    pub version: u64,
    pub size: u64,
    pub content_hash: Blake3,
    pub lsn: Lsn,
    /// True when every chunk was already resident, so this write added no bytes.
    pub deduplicated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcStats {
    /// A preview ([`Engine::preview_garbage`]): the counts below are what a
    /// collection would have done, and nothing was changed.
    pub dry_run: bool,
    pub chunks_claimed: u64,
    pub blobs_removed: u64,
    pub packed_blobs_removed: u64,
    /// Claimed chunks whose blob was already gone. Normal after an interrupted
    /// collection, not a problem.
    pub blobs_absent: u64,
    /// Claimed chunks left alone because an upload in flight holds them.
    pub chunks_pinned: u64,
}

/// What one compaction pass may do. The first three each keep a suffix of the
/// journal; compaction keeps the longest of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetentionPolicy {
    /// Keep segments created less than this long ago.
    pub older_than_ms: u64,
    /// Keep the segment holding this LSN and everything after it: the
    /// position the slowest follower or the latest checkpoint still needs.
    pub floor_lsn: Option<u64>,
    /// Keep at least this many bytes of the newest journal segments.
    pub retain_newest_bytes: u64,
    /// Compact only history of which at least this share of the records, in
    /// percent, describes nothing any more. Whatever does is copied, so without
    /// a minimum each pass rewrites a journal it cannot make any smaller.
    pub min_dead_percent: u8,
    /// Stop after this many segments; 0 for no limit. Lets a caller give the
    /// engine to others between two.
    pub max_segments: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactionStats {
    pub segments_examined: usize,
    pub segments_compacted: usize,
    pub records_copied: u64,
    pub bytes_reclaimed: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackStats {
    pub blobs_packed: usize,
    pub bytes_packed: u64,
    pub packs_created: usize,
}

/// Current filesystem capacity for the volume containing the vault.
///
/// This is physical device telemetry, not logical user quota accounting. It
/// includes the space consumed by the operating system and any other files on
/// the volume, while logical usage is derived from the SQLite index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeStats {
    pub capacity_bytes: u64,
    pub available_bytes: u64,
    pub used_bytes: u64,
}

/// Defers destructive maintenance while held. See [`Engine::hold_maintenance`].
#[derive(Debug)]
pub struct MaintenanceHold {
    holds: Arc<std::sync::atomic::AtomicUsize>,
}

impl Drop for MaintenanceHold {
    fn drop(&mut self) {
        self.holds.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

pub struct Engine<D: Durability + Clone, C: Chunker> {
    layout: Layout,
    node_id: NodeId,
    config: EngineConfig,
    durability: D,
    journal: JournalWriter<D>,
    blobs: Arc<BlobStore<D>>,
    chunks: Arc<ChunkEngine<C>>,
    index: Index,
    crypto: Option<crate::crypto::CryptoSuite>,
    /// Chunks held by uploads staging outside the engine. Collection never
    /// removes a pinned chunk.
    pins: Arc<ChunkPins>,
    /// Backups still copying and scrubs still reading. Destructive
    /// maintenance refuses while any is held.
    maintenance_holds: Arc<std::sync::atomic::AtomicUsize>,
    /// Shared pool of idle read-only SQLite connections reused by detached
    /// readers, blob readers, and upload stagers.
    reader_pool: Arc<ReaderPool>,
    /// The open group commit, if any: the LSN its first record received.
    group: Option<Lsn>,
    // Dropped last, releasing the data directory.
    _lock: DataDirLock<D>,
}

impl<D: Durability + Clone> Engine<D, FixedChunker> {
    /// Open with the default 4 MiB fixed chunker.
    pub fn open(root: &Path, durability: D, config: EngineConfig) -> Result<(Self, Recovery)> {
        Engine::open_with_chunker(root, durability, ChunkEngine::default(), config)
    }

    /// Rebuild the materialized index from scratch by removing `index.db` and
    /// replaying all historical journal segments from LSN 0.
    ///
    /// The old index is the only witness to how much history was acknowledged,
    /// so the journal is checked against it before it is removed. If the
    /// journal is damaged below, or ends before, what the index applied, this
    /// fails with both untouched; [`ReplayPolicy::SalvagePrefix`] is the
    /// explicit way to go on without the missing history.
    ///
    /// [`ReplayPolicy::SalvagePrefix`]: crate::journal::ReplayPolicy::SalvagePrefix
    pub fn rebuild_index(
        root: &Path,
        durability: D,
        config: EngineConfig,
    ) -> Result<(Self, Recovery)> {
        Self::rebuild_index_with_chunker(root, durability, ChunkEngine::default(), config)
    }

    /// Load unique vault salt if present in data directory.
    pub fn load_salt(root: &Path) -> Result<Option<Vec<u8>>> {
        Layout::new(root).load_salt()
    }
}

/// Choices `init` leaves to the operator.
#[derive(Debug, Clone, Copy, Default)]
pub struct InitOptions {
    /// Initialize on FAT32 or exFAT anyway. Those filesystems have no atomic
    /// rename-over-existing and no hard links, so a crash while a file is
    /// replaced can lose it. Network filesystems are refused regardless.
    pub allow_unsafe_filesystem: bool,
}

/// Journaled when a vault is first given a key; see [`Engine::unlock`].
const KEY_CHECK_CONFIG: &str = "vault.key_check";

/// Prepare a fresh data directory and mint its node identity and unique cryptographic salt.
///
/// Refuses a directory on a network or FAT filesystem; see
/// [`init_with_options`].
pub fn init(root: &Path) -> Result<NodeId> {
    init_with_options(
        root,
        &crate::durability::PlatformDurability,
        InitOptions::default(),
    )
}

/// Why `init` refuses a filesystem of this class, or `None` to proceed.
///
/// Network filesystems are always refused; FAT32 and exFAT unless the
/// operator accepted the risk; anything unrecognised is accepted.
pub fn filesystem_refusal(
    class: crate::durability::FilesystemClass,
    options: InitOptions,
) -> Option<&'static str> {
    match class {
        crate::durability::FilesystemClass::Network => Some(
            "a network filesystem. The daemon must own local storage: a network mount's \
             flush and rename guarantees are the server's. Use a local disk",
        ),
        crate::durability::FilesystemClass::Fat if !options.allow_unsafe_filesystem => Some(
            "which has no atomic rename-over-existing and no hard links, so a crash while \
             a file is replaced can lose it. Use a local NTFS, ext4, or APFS volume, or \
             pass --allow-unsafe-filesystem to accept the risk",
        ),
        _ => None,
    }
}

/// [`init`] with an explicit durability policy.
pub fn init_with<D: Durability>(root: &Path, durability: &D) -> Result<NodeId> {
    init_with_options(root, durability, InitOptions::default())
}

/// [`init`] with an explicit durability policy and operator choices.
///
/// The filesystem is probed before anything is created. A network
/// filesystem is refused: the daemon must own local storage, and a network
/// mount's flush and rename guarantees are the server's. FAT32 and exFAT
/// are refused unless `options.allow_unsafe_filesystem` accepts the risk. A
/// filesystem the probe does not recognise is accepted; diagnostics report
/// it.
///
/// Durability contract: when this returns, the directory layout, `SALT`, and
/// `node_id` are on stable storage. `node_id` is written last and marks a
/// finished init: a crash before it leaves a directory that `init` accepts
/// again, and a crash after it can never leave `node_id` without its `SALT`
/// (which would silently derive keys from the legacy global salt) or either
/// file half-written.
pub fn init_with_options<D: Durability>(
    root: &Path,
    durability: &D,
    options: InitOptions,
) -> Result<NodeId> {
    let probe = crate::durability::probe_filesystem(root);
    if let Some(reason) = filesystem_refusal(probe.class, options) {
        return Err(Error::UnsuitableFilesystem {
            root: root.to_path_buf(),
            fs_type: probe.fs_type,
            reason,
        });
    }

    durability
        .create_dir_all(root)
        .map_err(|e| Error::io(root, e))?;
    let layout = Layout::new(root);

    if layout.node_file().exists() {
        return Err(Error::AlreadyInitialized {
            root: root.to_path_buf(),
        });
    }

    crate::durability::keep_to_owner(root);
    for dir in [layout.journal(), layout.blobs(), layout.staging()] {
        durability
            .create_dir_all(&dir)
            .map_err(|e| Error::io(&dir, e))?;
    }

    let salt_bytes = random_bytes::<16>()?;
    durability
        .write_file_atomic(&layout.salt_file(), &salt_bytes)
        .map_err(|e| Error::io(layout.salt_file(), e))?;
    crate::failpoint!("init.after_salt");

    let node_id = NodeId::from_bytes(random_bytes::<16>()?);
    durability
        .write_file_atomic(&layout.node_file(), node_id.to_string().as_bytes())
        .map_err(|e| Error::io(layout.node_file(), e))?;
    crate::failpoint!("init.after_node_id");
    Ok(node_id)
}

impl<D: Durability + Clone, C: Chunker> Engine<D, C> {
    /// Clone the platform durability policy for derived-cache maintenance.
    /// Callers must still treat the journal, not cache files, as authoritative.
    pub fn durability(&self) -> D {
        self.durability.clone()
    }

    /// Attach a cryptographic suite without checking it against the vault.
    /// Anything that accepts writes should use [`Engine::unlock`].
    pub fn with_crypto(mut self, crypto: crate::crypto::CryptoSuite) -> Self {
        self.crypto = Some(crypto);
        self
    }

    /// Set or clear the cryptographic suite without checking it against the
    /// vault. Anything that accepts writes should use [`Engine::unlock`].
    pub fn set_crypto(&mut self, crypto: Option<crate::crypto::CryptoSuite>) {
        self.crypto = crypto;
    }

    /// Attach the vault key for a node that accepts writes, or confirm that
    /// the vault needs none. Call this once after opening, before any write.
    ///
    /// A key that is not the one the vault was encrypted with is refused
    /// ([`Error::VaultKeyMismatch`]), and so is a missing one
    /// ([`Error::VaultLocked`]). Before this check existed both were accepted:
    /// new files became unreadable with the right passphrase, or were stored in
    /// the clear.
    ///
    /// The first time a vault is given a key, a [`CryptoSuite::key_check`] of
    /// it is committed to the journal. It is durable when this returns, so no
    /// object can be encrypted under a key the vault does not record. A vault
    /// encrypted by an older version has none yet; its key must first decrypt
    /// an object already stored.
    pub fn unlock(&mut self, crypto: Option<CryptoSuite>) -> Result<()> {
        let Some(crypto) = crypto else {
            self.crypto = None;
            if self.recorded_key_check()?.is_some() || self.holds_encrypted_data()? {
                return Err(Error::VaultLocked);
            }
            return Ok(());
        };
        // A typo in the very first passphrase must not lock the vault to it:
        // while nothing is encrypted, another key may take its place.
        if self.holds_encrypted_data()? {
            self.check_key(&crypto)?;
        }
        let check = crypto.key_check();
        if self.recorded_key_check()?.as_ref() != Some(&check) {
            self.set_config(KEY_CHECK_CONFIG, &check)?;
        }
        self.crypto = Some(crypto);
        Ok(())
    }

    /// Whether any object version, in Trash or not, or any upload still in
    /// flight is encrypted.
    fn holds_encrypted_data(&self) -> Result<bool> {
        if !self.index.smallest_encrypted_versions(1)?.is_empty() {
            return Ok(true);
        }
        for session in self.index.sessions()? {
            if self.index.session_crypto_scheme(&session.session_id)? != Some(0) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// [`Engine::unlock`] for a node that only follows another one's journal.
    ///
    /// It may hold encrypted data without the key, because it never writes any
    /// of its own, and it must not journal anything itself. A wrong key is
    /// still refused.
    pub fn unlock_replica(&mut self, crypto: Option<CryptoSuite>) -> Result<()> {
        if let Some(crypto) = &crypto {
            self.check_key(crypto)?;
        }
        self.crypto = crypto;
        Ok(())
    }

    fn recorded_key_check(&self) -> Result<Option<String>> {
        self.index.config(KEY_CHECK_CONFIG)
    }

    /// Refuse a key that demonstrably is not this vault's.
    fn check_key(&self, crypto: &CryptoSuite) -> Result<()> {
        if let Some(recorded) = self.recorded_key_check()? {
            return if recorded == crypto.key_check() {
                Ok(())
            } else {
                Err(Error::VaultKeyMismatch)
            };
        }
        // No record: a vault from an older version, or one never encrypted.
        // One object that decrypts settles it. Several are tried because such
        // a vault may already hold files written under a mistyped passphrase,
        // and the smallest are the cheapest to read.
        const SAMPLES: u32 = 64;
        let reader = BlobReader::new(self.blobs.root(), self.layout.packs(), Some(crypto.clone()));
        let mut refused = false;
        for (object_id, version) in self.index.smallest_encrypted_versions(SAMPLES)? {
            let (Some(head), Some(body)) = (
                self.index.version(&object_id, version)?,
                self.index.planned_body(&object_id, version)?,
            ) else {
                continue;
            };
            let plan = ReadPlan {
                head,
                body: ReadBody::from(body),
            };
            match reader.stream(&plan, &mut std::io::sink()) {
                Ok(_) => return Ok(()),
                Err(Error::WrongKey) => refused = true,
                // A damaged or missing payload says nothing about the key.
                Err(_) => {}
            }
        }
        if refused {
            return Err(Error::VaultKeyMismatch);
        }
        Ok(())
    }

    /// The crypto scheme for a new upload. Refuses when the vault records a
    /// key other than the one attached, whatever path attached it: a replica
    /// promoted without its key must not start storing plaintext.
    fn write_scheme(&self) -> Result<u8> {
        match (self.recorded_key_check()?, &self.crypto) {
            (None, crypto) => Ok(u8::from(crypto.is_some())),
            (Some(_), None) => Err(Error::VaultLocked),
            (Some(recorded), Some(crypto)) if recorded == crypto.key_check() => Ok(1),
            (Some(_), Some(_)) => Err(Error::VaultKeyMismatch),
        }
    }

    /// Access active cryptographic suite if encryption is enabled.
    pub fn crypto(&self) -> Option<&crate::crypto::CryptoSuite> {
        self.crypto.as_ref()
    }

    /// True if at-rest encryption is active.
    pub fn is_encrypted(&self) -> bool {
        self.crypto.is_some()
    }

    /// Keep destructive maintenance (packing, garbage collection, pack and
    /// journal compaction) from running until the returned hold is dropped.
    ///
    /// A backup takes this under the engine together with its cutoff, then
    /// copies outside the engine; a detached scrub holds it while it reads.
    /// Maintenance checks the hold under the engine too, so an operation
    /// either finished before the hold was taken or cannot start until it is
    /// released: no file the holder has listed is moved or removed
    /// underneath it.
    pub fn hold_maintenance(&mut self) -> MaintenanceHold {
        self.maintenance_holds
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        MaintenanceHold {
            holds: self.maintenance_holds.clone(),
        }
    }

    /// Whether a [`MaintenanceHold`] is outstanding.
    pub fn maintenance_held(&self) -> bool {
        self.maintenance_holds
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
    }

    fn ensure_maintenance_allowed(&self, operation: &'static str) -> Result<()> {
        if self.group.is_some() {
            return Err(Error::InsideGroup { operation });
        }
        if self.maintenance_held() {
            return Err(Error::MaintenanceHeld { operation });
        }
        Ok(())
    }

    /// Flush the active journal segment and return the last LSN included in a
    /// consistent maintenance snapshot.
    pub fn backup_cutoff_lsn(&mut self) -> Result<Lsn> {
        self.journal.sync()?;
        Ok(self.journal.next_lsn().saturating_sub(1))
    }

    /// Open an initialized data directory, recovering it in the process.
    ///
    /// Recovery runs unconditionally, not only after a crash. A recovery path
    /// that runs only after crashes is a recovery path nobody has tested.
    pub fn open_with_chunker(
        root: &Path,
        durability: D,
        chunks: ChunkEngine<C>,
        config: EngineConfig,
    ) -> Result<(Self, Recovery)> {
        let (layout, lock) = Self::lock_data_dir(root, &durability)?;
        Self::open_locked(layout, lock, durability, chunks, config)
    }

    /// Check the directory is initialized and take its exclusive lock. Nothing
    /// in the data directory may be touched before this succeeds.
    fn lock_data_dir(root: &Path, durability: &D) -> Result<(Layout, DataDirLock<D>)> {
        let layout = Layout::new(root);
        if !layout.node_file().exists() {
            return Err(Error::NotInitialized {
                root: root.to_path_buf(),
            });
        }

        // Before anything else: no two daemons may share a data directory.
        let lock = DataDirLock::acquire(&layout.lock(), durability.clone())?;
        Ok((layout, lock))
    }

    fn open_locked(
        layout: Layout,
        lock: DataDirLock<D>,
        durability: D,
        chunks: ChunkEngine<C>,
        config: EngineConfig,
    ) -> Result<(Self, Recovery)> {
        let node_id = read_node_id(&layout.node_file())?;

        let mut index = Index::open(&layout.index())?;
        index.bind_node(node_id)?;
        let index_check = index.integrity_check(true)?;
        if index_check != "ok" {
            return Err(Error::IndexCorrupt {
                detail: index_check,
            });
        }

        // An index whose cursor is older than the oldest retained journal
        // record cannot catch up: the records it lacks were compacted away.
        // Compaction makes the index durable before it drops a segment, so
        // this needs the index to have lost synced transactions (a device
        // that ignores flushes) or an old index.db restored by hand. The
        // index is derived, so rebuilding it from the journal loses nothing
        // but in-flight upload sessions.
        let index_rebuilt = index_predates_journal(&index, &layout.journal())?;
        if index_rebuilt {
            drop(index);
            remove_index_files(&layout)?;
            index = Index::open(&layout.index())?;
            index.bind_node(node_id)?;
        }

        let blobs = BlobStore::open(&layout.blobs(), &layout.staging(), durability.clone())?;
        let engine_durability = durability.clone();

        // A process that died may have created what is found here without
        // getting to flush its name: the node's identity, the directories of
        // the store, the one for packs. Everything below relies on them.
        for dir in [&layout.root, &layout.blobs()] {
            durability.sync_dir(dir).map_err(|e| Error::io(dir, e))?;
        }

        // One pass: recover the journal and materialize whatever the index has
        // not seen. The writer position and the index cursor come from the same
        // scan, so they cannot drift.
        let resume_from = index.resume_from()?;
        // `None` is an optional record kind this version ignores; the index
        // cursor still advances past it.
        let mut pending: Vec<(Lsn, Option<Record>)> = Vec::new();
        let mut records_applied = 0u64;

        let (journal, replay) = JournalWriter::open_with(
            &layout.journal(),
            node_id,
            durability,
            config.journal.clone(),
            resume_from,
            |lsn, kind, _flags, payload| {
                pending.push((lsn, Record::decode(kind, payload, lsn)?));
                if pending.len() >= REPLAY_BATCH {
                    records_applied += index.apply_entries(&pending)?;
                    pending.clear();
                }
                Ok(())
            },
        )?;
        if !pending.is_empty() {
            records_applied += index.apply_entries(&pending)?;
        }

        // The index only ever applies records after their journal sync, so an
        // index cursor beyond the recovered journal means acknowledged history
        // has gone missing from disk. Opening anyway would reuse those LSNs for
        // new records. Rebuilding the index is the explicit way to accept it.
        let index_next = index.resume_from()?;
        if index_next > journal.next_lsn() {
            return Err(Error::IndexAhead {
                index_next,
                journal_next: journal.next_lsn(),
            });
        }

        // Recover pack locations from the self-describing pack files. A pack
        // the index already knows was indexed in one transaction after it was
        // durable, so only unknown packs (a fresh or rebuilt index, or a crash
        // between writing a pack and indexing it) are read and verified here.
        // Reading every pack on every boot would scale with the whole store.
        let known_packs: std::collections::HashSet<String> =
            index.list_pack_ids()?.into_iter().collect();
        let pack_scan =
            crate::pack::scan_pack_dir_report(&layout.packs(), &|id| known_packs.contains(id))?;
        if !pack_scan.entries.is_empty() {
            let found = pack_scan.entries.iter().map(|entry| entry.1.as_str());
            crate::pack::flush_packs(&layout.packs(), &found.collect(), &engine_durability)?;
            index.insert_pack_entries_if_absent(&pack_scan.entries)?;
        }

        let mut engine = Engine {
            layout,
            node_id,
            config,
            durability: engine_durability,
            journal,
            blobs: Arc::new(blobs),
            chunks: Arc::new(chunks),
            index,
            crypto: None,
            pins: Arc::default(),
            maintenance_holds: Arc::default(),
            reader_pool: Arc::new(ReaderPool::new()),
            group: None,
            _lock: lock,
        };

        let (sessions_swept, staging_swept) = engine.sweep_staging(now_unix_ms())?;

        let recovery = Recovery {
            journal: replay,
            index_rebuilt,
            records_applied,
            sessions_swept,
            staging_swept,
            index_check,
            pack_damage: pack_scan.damage,
        };
        Ok((engine, recovery))
    }

    /// Rebuild the materialized index from scratch by removing `index.db` and
    /// replaying all historical journal segments from LSN 0.
    ///
    /// The old index is the only witness to how much history was acknowledged,
    /// so the journal is checked against it before it is removed. If the
    /// journal is damaged below, or ends before, what the index applied, this
    /// fails with both untouched; [`ReplayPolicy::SalvagePrefix`] is the
    /// explicit way to go on without the missing history.
    ///
    /// [`ReplayPolicy::SalvagePrefix`]: crate::journal::ReplayPolicy::SalvagePrefix
    pub fn rebuild_index_with_chunker(
        root: &Path,
        durability: D,
        chunks: ChunkEngine<C>,
        config: EngineConfig,
    ) -> Result<(Self, Recovery)> {
        // Take the lock first: a running node must never have its index
        // removed underneath it.
        let (layout, lock) = Self::lock_data_dir(root, &durability)?;
        if config.journal.replay_policy == crate::journal::ReplayPolicy::Strict {
            check_journal_reaches_index(&layout)?;
        }
        remove_index_files(&layout)?;
        Self::open_locked(layout, lock, durability, chunks, config)
    }

    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    pub fn index(&self) -> &Index {
        &self.index
    }

    pub fn next_lsn(&self) -> Lsn {
        self.journal.next_lsn()
    }

    /// Bring the index up to the journal, replaying any durable records it
    /// has not materialized, then require it to be current.
    ///
    /// An index apply can fail after its record's fsync. The commit point has
    /// passed, so the record is history, and the index cursor stays behind it.
    /// The next caller replays the missing records from the journal here,
    /// exactly as opening the data directory would, instead of every write
    /// failing until a restart. Nothing is replayed while appended records
    /// are still unsynced or after the writer has failed: those records are
    /// not known to be history yet.
    ///
    /// An index with no cursor at all is never caught up here: a running
    /// engine always has one once anything is journaled, so its absence means
    /// the index was changed underneath the engine.
    pub fn ensure_index_current(&mut self) -> Result<()> {
        // A stopped writer accepts nothing until reopen; say so rather than
        // report the index it left behind as merely stale.
        self.journal.ensure_usable()?;
        let cursor = self.index.last_applied_lsn()?;
        let index_next = cursor.map_or(0, |lsn| lsn + 1);
        let journal_next = self.journal.next_lsn();
        if index_next == journal_next {
            return Ok(());
        }
        if cursor.is_some()
            && index_next < journal_next
            && self.journal.durable_next_lsn() == journal_next
            && self.catch_up_index(index_next, journal_next).is_err()
        {
            // The records stay in the journal; the next caller or a reopen
            // tries again. This operation must not proceed either way.
            return Err(Error::IndexStale {
                index_next,
                journal_next,
            });
        }
        self.require_current_index()
    }

    /// Make the index durable through its cursor and record that in the
    /// journal as a [`Checkpoint`]. Returns the checkpointed LSN.
    ///
    /// A checkpoint is what makes journal retention safe: compaction may only
    /// drop records an index can never roll back past, because a power loss
    /// can undo index transactions committed at `synchronous = NORMAL`, and
    /// replay can only redo them from records the journal still holds. No
    /// record is appended when nothing but the previous checkpoint has been
    /// applied since it, so an idle node does not grow its journal.
    pub fn checkpoint(&mut self) -> Result<Option<Lsn>> {
        if self.group.is_some() {
            return Err(Error::InsideGroup {
                operation: "checkpoint",
            });
        }
        self.ensure_index_current()?;
        let Some(up_to_lsn) = self.index.sync_durable()? else {
            return Ok(None);
        };
        let previous = self.index.checkpoint_lsn()?;
        if previous.is_some_and(|previous| up_to_lsn <= previous.saturating_add(1)) {
            return Ok(previous);
        }
        let record = Record::Checkpoint(Checkpoint {
            up_to_lsn,
            created_at_unix_ms: now_unix_ms(),
        });
        self.commit_record(&record, None)?;
        Ok(Some(up_to_lsn))
    }

    /// Replay durable records `from..to` from the journal into the index.
    fn catch_up_index(&mut self, from: Lsn, to: Lsn) -> Result<u64> {
        let mut pending: Vec<(Lsn, Option<Record>)> = Vec::new();
        let outcome = crate::journal::replay::replay(
            &self.layout.journal(),
            self.node_id,
            from,
            |lsn, kind, _flags, payload| {
                if lsn < to {
                    pending.push((lsn, Record::decode(kind, payload, lsn)?));
                }
                Ok(())
            },
        )?;
        // Every record below `to` was synced by this writer, so a live journal
        // has no torn tail to find. If replay sees one anyway, trust nothing
        // and leave recovery to a reopen.
        if outcome.truncation.is_some() || outcome.next_lsn != to {
            return Err(Error::IndexStale {
                index_next: from,
                journal_next: to,
            });
        }
        let mut applied = 0;
        for batch in pending.chunks(REPLAY_BATCH) {
            applied += self.index.apply_entries(batch)?;
        }
        Ok(applied)
    }

    /// Start a group commit: several commits sharing one journal fsync.
    ///
    /// Until [`Self::finish_group`], every commit is appended to the journal
    /// without a sync and applied inside one index transaction, so each sees
    /// the commits before it (version numbers, idempotency keys, quotas)
    /// while readers see none of them. A commit made inside a group returns
    /// before it is durable: **nothing it returns may be acknowledged until
    /// `finish_group` succeeds.** Maintenance and checkpoints refuse to run
    /// inside a group.
    ///
    /// A group left open by a caller that never finished it is finished
    /// first. Its records are whole; they may become history although nobody
    /// was told so, which replay allows for any unacknowledged write.
    pub fn begin_group(&mut self) -> Result<()> {
        if self.group.is_some() {
            self.finish_group()?;
        }
        self.ensure_index_current()?;
        self.index.begin_group()?;
        self.group = Some(self.journal.next_lsn());
        Ok(())
    }

    /// Whether a group commit is open.
    pub fn in_group(&self) -> bool {
        self.group.is_some()
    }

    /// Make the open group durable, then visible. This is its commit point.
    ///
    /// - `Ok`: every commit the group made is durable and materialized.
    /// - `Err(IndexBehind)`: the journal sync passed, so every record is
    ///   history, but the index transaction did not commit; the next write
    ///   replays them into the index. Report them as durable.
    /// - Any other error: the sync failed, the index transaction is rolled
    ///   back, and nothing the group made may be acknowledged. The journal
    ///   writer refuses all work until the data directory is reopened.
    pub fn finish_group(&mut self) -> Result<()> {
        let Some(first_lsn) = self.group.take() else {
            return Ok(());
        };
        crate::failpoint!("group.before_sync");
        // ------------------------- COMMIT POINT -------------------------
        if let Err(error) = self.journal.sync() {
            self.index.rollback_group();
            return Err(error);
        }
        crate::failpoint!("group.after_sync");
        if let Err(source) = self.index.commit_group() {
            return Err(Error::IndexBehind {
                lsn: self.journal.next_lsn().saturating_sub(1).max(first_lsn),
                source: Box::new(source),
            });
        }
        crate::failpoint!("group.after_index_commit");
        Ok(())
    }

    /// Journal `records` as one durable unit, then materialize them.
    ///
    /// The index must be current first: records appended behind a stale index
    /// could only be applied by skipping the ones it lacks. Every record is
    /// encoded before any is written, one fsync covers them all (the commit
    /// point), and one index transaction applies them all. `failpoint` names
    /// the crash point between the two, for callers the harness targets.
    ///
    /// Inside a group the sync is left to [`Self::finish_group`] and the
    /// apply lands in the group's transaction. A failed apply there still
    /// reports `IndexBehind`, because the record will be made durable with
    /// the group; later commits in the group are then refused as stale
    /// rather than applied past it.
    fn commit_records(
        &mut self,
        records: &[Record],
        failpoint: Option<&'static str>,
    ) -> Result<Vec<Lsn>> {
        if records.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_index_current()?;
        let lsns = self.journal.append_all(records)?;

        if self.group.is_some() {
            let pairs: Vec<(Lsn, Record)> =
                lsns.iter().copied().zip(records.iter().cloned()).collect();
            if let Err(source) = self.index.apply_all(&pairs) {
                return Err(Error::IndexBehind {
                    lsn: lsns.last().copied().unwrap_or_default(),
                    source: Box::new(source),
                });
            }
            return Ok(lsns);
        }

        // ------------------------- COMMIT POINT -------------------------
        self.journal.sync()?;
        if let Some(name) = failpoint {
            crate::failpoint::eval(name);
        }

        let pairs: Vec<(Lsn, Record)> = lsns.iter().copied().zip(records.iter().cloned()).collect();
        if let Err(source) = self.index.apply_all(&pairs) {
            return Err(Error::IndexBehind {
                lsn: lsns.last().copied().unwrap_or_default(),
                source: Box::new(source),
            });
        }
        Ok(lsns)
    }

    /// [`Self::commit_records`] for a single record.
    fn commit_record(&mut self, record: &Record, failpoint: Option<&'static str>) -> Result<Lsn> {
        let lsns = self.commit_records(std::slice::from_ref(record), failpoint)?;
        lsns.first().copied().ok_or(Error::IndexStale {
            index_next: self.journal.next_lsn(),
            journal_next: self.journal.next_lsn(),
        })
    }

    /// Refuse admission or collection using an index that has not materialized
    /// all durable journal records. This check never commits an operation;
    /// see [`Self::ensure_index_current`] for catching the index up.
    pub fn require_current_index(&self) -> Result<()> {
        let index_next = self.index.resume_from()?;
        let journal_next = self.journal.next_lsn();
        if index_next != journal_next {
            return Err(Error::IndexStale {
                index_next,
                journal_next,
            });
        }
        Ok(())
    }

    // ---- write path ----

    /// Stream an object in and commit it.
    pub fn put<R: Read>(&mut self, name: &str, reader: R) -> Result<Committed> {
        self.put_with(name, reader, Vec::new(), None)
    }

    /// Stream an object in and commit it, unless this token has been seen.
    ///
    /// A retry after a lost response returns the original result rather than
    /// writing a second version. The token rides in the commit record, so it
    /// survives an index rebuild.
    pub fn put_idempotent<R: Read>(
        &mut self,
        name: &str,
        token: &str,
        reader: R,
    ) -> Result<Committed> {
        if let Some(committed) = self.idempotent_commit(name, token)? {
            return Ok(committed);
        }
        self.put_with(name, reader, Vec::new(), Some(token))
    }

    /// Resolve a durable retry for this exact logical name, including its owner
    /// prefix. Legacy unscoped journal keys are accepted only for the same name.
    pub fn idempotent_commit(&self, name: &str, token: &str) -> Result<Option<Committed>> {
        for key in [scoped_idempotency_key(name, token), token.to_string()] {
            if let Some((object_id, version)) = self.index.idempotent_result(&key)? {
                if let Some(existing) = self.index.version(&object_id, version)? {
                    if existing.name != name {
                        continue;
                    }
                    return Ok(Some(Committed {
                        object_id: existing.object_id,
                        name: existing.name,
                        version: existing.version,
                        size: existing.size,
                        content_hash: existing.content_hash,
                        lsn: existing.lsn,
                        deduplicated: true,
                    }));
                }
            }
        }
        Ok(None)
    }

    /// Stream an object in with caller metadata attached.
    pub fn put_with<R: Read>(
        &mut self,
        name: &str,
        reader: R,
        user_meta: Vec<(String, String)>,
        idempotency_token: Option<&str>,
    ) -> Result<Committed> {
        self.put_with_quota_internal(name, reader, user_meta, idempotency_token, None, None)
    }

    /// Stream and commit an object together with a durable quota delta.
    ///
    /// The object record and quota record share one journal sync. The returned
    /// `Committed::lsn` is the object LSN; the quota record is immediately next
    /// and is included in the same durability boundary.
    pub fn put_with_quota<R: Read>(
        &mut self,
        name: &str,
        reader: R,
        scope_id: &str,
    ) -> Result<Committed> {
        if scope_id.is_empty() {
            return Err(Error::Encode("quota scope id may not be empty".to_string()));
        }
        self.put_with_quota_internal(name, reader, Vec::new(), None, Some(scope_id), None)
    }

    /// Commit a Drop upload only if the durable cumulative scope usage fits
    /// its cap. Admission happens before the journal commit while serialized
    /// with all other writes; process-local reservations are not authority.
    pub fn put_with_quota_limit<R: Read>(
        &mut self,
        name: &str,
        reader: R,
        scope_id: &str,
        max_bytes: Option<u64>,
    ) -> Result<Committed> {
        if scope_id.is_empty() {
            return Err(Error::Encode("quota scope id may not be empty".to_string()));
        }
        self.put_with_quota_internal(name, reader, Vec::new(), None, Some(scope_id), max_bytes)
    }

    fn put_with_quota_internal<R: Read>(
        &mut self,
        name: &str,
        reader: R,
        user_meta: Vec<(String, String)>,
        idempotency_token: Option<&str>,
        quota_scope: Option<&str>,
        quota_max: Option<u64>,
    ) -> Result<Committed> {
        if user_meta.iter().any(|(key, _)| key == IDEMPOTENCY_META_KEY) {
            return Err(Error::ReservedMetaKey {
                key: IDEMPOTENCY_META_KEY.to_string(),
            });
        }
        let stager = self.begin_put(name)?;
        let session_id = stager.session_id().to_string();
        let staged = match stager.write(reader) {
            Ok(staged) => staged,
            Err(e) => {
                self.discard_session(&session_id);
                return Err(e);
            }
        };
        self.commit_put(staged, user_meta, idempotency_token, quota_scope, quota_max)
    }

    /// Open an upload: admit it against the index and free space, and create
    /// the disposable session its staging lives under.
    ///
    /// The returned [`Stager`] streams bytes into the blob store without the
    /// engine, so callers should release any lock around the engine while it
    /// runs. Nothing is committed until [`Engine::commit_put`].
    pub fn begin_put(&mut self, name: &str) -> Result<Stager<D, C>> {
        self.ensure_index_current()?;
        self.ensure_free_space()?;
        let scheme = self.write_scheme()?;
        let session_id = new_session_id()?;
        self.index
            .create_session(&session_id, name, now_unix_ms())?;
        if let Err(e) = self.index.set_session_crypto_scheme(&session_id, scheme) {
            self.discard_session(&session_id);
            return Err(e);
        }
        Ok(Stager {
            blobs: self.blobs.clone(),
            chunks: self.chunks.clone(),
            crypto: self.crypto.clone(),
            context: self.staging_context(),
            session_id,
            name: name.to_string(),
            crypto_scheme: scheme,
        })
    }

    /// Abandon a session whose staging failed or will not be committed.
    /// Nothing was acknowledged; this only tidies up early.
    pub fn abandon_upload(&mut self, session_id: &str) {
        self.discard_session(session_id);
    }

    /// Commit a staged upload.
    ///
    /// Durability contract: every chunk was synced into `blobs/` by the
    /// stager, and is confirmed resident here, under the engine, before the
    /// commit record is appended. The journal fsync is the commit point;
    /// nothing before it is acknowledged. The staged chunks stay pinned until
    /// this returns, by which time the index references them.
    ///
    /// The session is discarded on every outcome. A retry token already
    /// committed for this name returns that commit instead of writing again.
    pub fn commit_put(
        &mut self,
        staged: StagedUpload,
        mut user_meta: Vec<(String, String)>,
        idempotency_token: Option<&str>,
        quota_scope: Option<&str>,
        quota_max: Option<u64>,
    ) -> Result<Committed> {
        let session_id = staged.session_id.clone();
        let result = (|| {
            self.ensure_index_current()?;
            if user_meta.iter().any(|(key, _)| key == IDEMPOTENCY_META_KEY) {
                return Err(Error::ReservedMetaKey {
                    key: IDEMPOTENCY_META_KEY.to_string(),
                });
            }
            if let Some(token) = idempotency_token {
                if let Some(committed) = self.idempotent_commit(&staged.name, token)? {
                    return Ok(committed);
                }
            }
            let crypto_now = u8::from(self.crypto.is_some());
            if staged.crypto_scheme != crypto_now {
                return Err(Error::Crypto(
                    "the vault key changed while this upload was staging".to_string(),
                ));
            }
            self.ensure_staged_resident(&staged.outcome.body)?;
            self.commit_staged_outcome(
                &staged.name,
                &staged.outcome,
                &mut user_meta,
                idempotency_token,
                quota_scope,
                quota_max,
            )
        })();
        // Whatever happened, the session is garbage now. After IndexBehind
        // the commit is durable and the index catches up on reopen.
        self.discard_session(&session_id);
        // Pins are released only now, after the index references the chunks.
        drop(staged);
        result
    }

    /// Every chunk a staged upload names must still be resident before its
    /// commit record may be appended. Pins keep collection away from them;
    /// this closes the remaining window in which a collection that decided
    /// before a pin was taken committed afterwards.
    fn ensure_staged_resident(&self, body: &Body) -> Result<()> {
        let Body::Chunked(chunks) = body else {
            return Ok(());
        };
        let packs_dir = self.layout.packs();
        let mut checked = std::collections::HashSet::new();
        for chunk in chunks {
            if !checked.insert(chunk.hash) {
                continue;
            }
            if !crate::upload::chunk_resident(&self.blobs, &self.index, &packs_dir, &chunk.hash)? {
                return Err(Error::StagedChunkVanished {
                    hash: chunk.hash.to_hex(),
                });
            }
        }
        Ok(())
    }

    fn commit_staged_outcome(
        &mut self,
        name: &str,
        outcome: &crate::chunk::WriteOutcome,
        user_meta: &mut Vec<(String, String)>,
        idempotency_token: Option<&str>,
        quota_scope: Option<&str>,
        quota_max: Option<u64>,
    ) -> Result<Committed> {
        let now = now_unix_ms();
        if let (Some(scope), Some(max)) = (quota_scope, quota_max) {
            let size = self.index.quota_usage(scope)?.saturating_add(outcome.size);
            if size > max {
                return Err(Error::ObjectTooLarge { size, max });
            }
        }

        let (object_id, version) = self.next_identity(name)?;
        if let Some(token) = idempotency_token {
            user_meta.push((
                IDEMPOTENCY_META_KEY.to_string(),
                scoped_idempotency_key(name, token),
            ));
        }

        let deduplicated = matches!(outcome.body, Body::Chunked(_)) && outcome.new_chunks == 0;

        let record = Record::ObjectCommit(ObjectCommit {
            object_id,
            name: name.to_string(),
            version,
            size: outcome.size,
            content_hash: outcome.content_hash,
            body: outcome.body.clone(),
            user_meta: std::mem::take(user_meta),
            created_at_unix_ms: now,
            crypto_scheme: if self.crypto.is_some() { 1 } else { 0 },
        });

        // ------------------------- COMMIT POINT -------------------------
        // When quota accounting is requested, append both control-plane
        // records before one journal sync. No caller can observe either one
        // without the other after a crash.
        let lsn = if let Some(scope_id) = quota_scope {
            let quota = Record::QuotaUsage(crate::journal::QuotaUsage {
                scope_id: scope_id.to_string(),
                bytes: self
                    .index
                    .quota_usage(scope_id)?
                    .saturating_add(outcome.size),
                committed_at_unix_ms: now,
            });
            let lsns = self.commit_records(&[record, quota], Some("engine.after_commit_point"))?;
            lsns.first().copied().unwrap_or_default()
        } else {
            self.commit_record(&record, Some("engine.after_commit_point"))?
        };
        // Past this line the object exists. Nothing below may report a failure
        // that suggests otherwise.

        crate::failpoint!("engine.before_session_cleanup");

        Ok(Committed {
            object_id,
            name: name.to_string(),
            version,
            size: outcome.size,
            content_hash: outcome.content_hash,
            lsn,
            deduplicated,
        })
    }

    fn staging_context(&self) -> StagingContext {
        StagingContext {
            pins: self.pins.clone(),
            index_path: self.layout.index(),
            packs_dir: self.layout.packs(),
            space: self.space_floor(),
            reader_pool: self.reader_pool.clone(),
        }
    }

    fn space_floor(&self) -> SpaceFloor {
        SpaceFloor {
            root: self.layout.root().to_path_buf(),
            bytes: self.config.free_bytes_floor,
            fraction: self.config.free_fraction_floor,
        }
    }

    /// Record a configuration value in the journal.
    ///
    /// Journaled rather than kept node-local so that a rebuilt index still knows
    /// the quotas and credentials the operator set.
    pub fn set_config(&mut self, key: &str, value: &str) -> Result<Lsn> {
        let record = Record::ConfigSet(ConfigSet {
            key: key.to_string(),
            value: value.to_string(),
            set_at_unix_ms: now_unix_ms(),
        });
        let lsn = self.commit_record(&record, None)?;
        Ok(lsn)
    }

    /// Set several keys with one fsync. All of them are durable once this
    /// returns; after a crash before that, any leading part may have applied.
    pub fn set_configs(&mut self, entries: &[(String, String)]) -> Result<Vec<Lsn>> {
        let now = now_unix_ms();
        let records: Vec<Record> = entries
            .iter()
            .map(|(key, value)| {
                Record::ConfigSet(ConfigSet {
                    key: key.clone(),
                    value: value.clone(),
                    set_at_unix_ms: now,
                })
            })
            .collect();
        self.commit_batch(&records)
    }

    /// Commit one configuration mutation and its redacted security event in
    /// the same journal fsync boundary.
    pub fn set_config_with_security_event(
        &mut self,
        key: &str,
        value: &str,
        event: SecurityEvent,
    ) -> Result<Lsn> {
        let records = [
            Record::ConfigSet(ConfigSet {
                key: key.to_string(),
                value: value.to_string(),
                set_at_unix_ms: now_unix_ms(),
            }),
            Record::SecurityEvent(event),
        ];
        let lsns = self.commit_batch(&records)?;
        lsns.first()
            .copied()
            .ok_or_else(|| Error::Encode("security event commit returned no LSN".to_string()))
    }

    /// Commit several configuration mutations and one redacted security event
    /// in one journal sync. The configuration list must not be empty.
    pub fn set_configs_with_security_event(
        &mut self,
        entries: &[(String, String)],
        event: SecurityEvent,
    ) -> Result<Vec<Lsn>> {
        if entries.is_empty() {
            return Err(Error::Encode(
                "configuration event commit requires at least one entry".to_string(),
            ));
        }
        let mut records = Vec::with_capacity(entries.len() + 1);
        for (key, value) in entries {
            records.push(Record::ConfigSet(ConfigSet {
                key: key.clone(),
                value: value.clone(),
                set_at_unix_ms: now_unix_ms(),
            }));
        }
        records.push(Record::SecurityEvent(event));
        self.commit_batch(&records)
    }

    /// Commit a redacted security event through the normal journal commit
    /// point. This is used for durable operational actions that do not alter
    /// object metadata.
    pub fn commit_security_event(&mut self, event: SecurityEvent) -> Result<Lsn> {
        let lsns = self.commit_batch(&[Record::SecurityEvent(event)])?;
        lsns.first()
            .copied()
            .ok_or_else(|| Error::Encode("security event commit returned no LSN".to_string()))
    }

    pub fn config(&self, key: &str) -> Result<Option<String>> {
        self.index.config(key)
    }

    pub fn config_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        self.index.config_prefix(prefix)
    }

    /// Read the materialized total for a durable quota scope.
    pub fn quota_usage(&self, scope_id: &str) -> Result<u64> {
        self.index.quota_usage(scope_id)
    }

    /// Tombstone every live version of a name.
    pub fn delete(&mut self, name: &str) -> Result<bool> {
        Ok(self.delete_with_lsn(name)?.is_some())
    }

    /// Tombstone every live version of a name and return the committed LSN.
    pub fn delete_with_lsn(&mut self, name: &str) -> Result<Option<Lsn>> {
        let Some(head) = self.index.head(name)? else {
            return Ok(None);
        };

        let record = Record::ObjectDelete(ObjectDelete {
            object_id: head.object_id,
            name: name.to_string(),
            version: None,
            deleted_at_unix_ms: now_unix_ms(),
        });

        let lsn = self.commit_record(&record, None)?;
        Ok(Some(lsn))
    }

    /// Restore every deleted version belonging to a visible name. All payloads
    /// are verified before the journal commit, so a corrupt or missing blob
    /// leaves the trash entry untouched.
    pub fn restore_with_lsn(&mut self, name: &str) -> Result<Option<Lsn>> {
        self.restore_names(&[name.to_string()], true)
    }

    /// [`Self::restore_with_lsn`] for a caller that has just verified the
    /// payloads with [`EngineReader::verify_trash`]. Reading them again here
    /// would keep every other writer waiting.
    pub fn restore_verified_with_lsn(&mut self, name: &str) -> Result<Option<Lsn>> {
        self.restore_names(&[name.to_string()], false)
    }

    /// Restore every recoverable object below an owner-scoped prefix in one
    /// journal sync. A failed verification aborts the complete operation.
    pub fn restore_all_with_lsn(&mut self, prefix: &str) -> Result<Option<Lsn>> {
        let names = self.trash_names(prefix)?;
        self.restore_names(&names, true)
    }

    /// [`Self::restore_all_with_lsn`] after [`EngineReader::verify_trash`].
    pub fn restore_all_verified_with_lsn(&mut self, prefix: &str) -> Result<Option<Lsn>> {
        let names = self.trash_names(prefix)?;
        self.restore_names(&names, false)
    }

    fn trash_names(&self, prefix: &str) -> Result<Vec<String>> {
        Ok(self
            .index
            .list_trash(prefix, None, usize::MAX)?
            .into_iter()
            .map(|version| version.name)
            .collect())
    }

    fn restore_names(&mut self, names: &[String], verify: bool) -> Result<Option<Lsn>> {
        let mut records = Vec::new();
        for name in names {
            records.extend(self.restore_records_for_name(name, verify)?);
        }
        if records.is_empty() {
            return Ok(None);
        }
        let lsns = self.commit_batch(&records)?;
        Ok(lsns.last().copied())
    }

    /// Permanently remove every deleted version for a name. This is the
    /// explicit "delete forever" path; payload bytes still pass through the
    /// normal tombstone and GC safety rules.
    pub fn purge_with_lsn(&mut self, name: &str) -> Result<Option<Lsn>> {
        let records = self.purge_records_for_name(name)?;
        if records.is_empty() {
            return Ok(None);
        }
        let lsns = self.commit_batch(&records)?;
        Ok(lsns.last().copied())
    }

    /// Permanently remove all deleted versions below an owner-scoped prefix.
    pub fn purge_all_with_lsn(&mut self, prefix: &str) -> Result<Option<Lsn>> {
        let names = self
            .index
            .list_trash(prefix, None, usize::MAX)?
            .into_iter()
            .map(|version| version.name)
            .collect::<Vec<_>>();
        let mut records = Vec::new();
        for name in names {
            records.extend(self.purge_records_for_name(&name)?);
        }
        if records.is_empty() {
            return Ok(None);
        }
        let lsns = self.commit_batch(&records)?;
        Ok(lsns.last().copied())
    }

    /// Journal permanent purge records for Trash entries and overwritten
    /// versions past their retention. This is called by the GC worker before
    /// collection. At most a few thousand are purged by one call; call again
    /// until it returns `None`.
    pub fn purge_expired_with_lsn(&mut self, now_ms: u64) -> Result<Option<Lsn>> {
        let cutoff = |retention: Duration| now_ms.saturating_sub(retention.as_millis() as u64);
        let mut records = self
            .index
            .expired_trash(cutoff(TRASH_RETENTION), PURGE_BATCH)?
            .into_iter()
            .map(|version| {
                Record::ObjectPurge(ObjectPurge {
                    object_id: version.object_id,
                    name: version.name,
                    version: version.version,
                    purged_at_unix_ms: now_ms,
                })
            })
            .collect::<Vec<_>>();
        let old = self
            .index
            .expired_old_versions(cutoff(OLD_VERSION_RETENTION), PURGE_BATCH)?;
        records.extend(purge_old_version_records(old, now_ms));
        self.commit_purge(&records)
    }

    /// Permanently remove overwritten versions of a live name: one of them, or
    /// all. The head is never touched. `None` if there was nothing to remove.
    pub fn purge_old_versions(&mut self, name: &str, version: Option<u64>) -> Result<Option<Lsn>> {
        let old = self.index.old_versions_of(name, version)?;
        let records = purge_old_version_records(old, now_unix_ms());
        self.commit_purge(&records)
    }

    /// Permanently remove the overwritten versions below an owner-scoped
    /// prefix. At most a few thousand are removed by one call; call again
    /// until it returns `None`.
    pub fn purge_all_old_versions(&mut self, prefix: &str) -> Result<Option<Lsn>> {
        let old = self.index.oldest_old_versions(prefix, PURGE_BATCH)?;
        let records = purge_old_version_records(old, now_unix_ms());
        self.commit_purge(&records)
    }

    /// Permanently remove the longest replaced versions below an owner-scoped
    /// prefix until they hold at most `keep_bytes` in total. At most a few
    /// thousand are removed by one call; call again until it returns `None`.
    pub fn trim_old_versions(&mut self, prefix: &str, keep_bytes: u64) -> Result<Option<Lsn>> {
        let mut held = self.index.old_version_usage(prefix)?;
        if held <= keep_bytes {
            return Ok(None);
        }
        let mut old = self.index.oldest_old_versions(prefix, PURGE_BATCH)?;
        let enough = old.iter().position(|old| {
            let done = held <= keep_bytes;
            // At least what removing it frees: a version with the content of
            // the next one frees nothing, and the next call sees to that.
            held = held.saturating_sub(old.version.size);
            done
        });
        old.truncate(enough.unwrap_or(old.len()));
        let records = purge_old_version_records(old, now_unix_ms());
        self.commit_purge(&records)
    }

    fn commit_purge(&mut self, records: &[Record]) -> Result<Option<Lsn>> {
        if records.is_empty() {
            return Ok(None);
        }
        let lsns = self.commit_batch(records)?;
        Ok(lsns.last().copied())
    }

    /// Make an overwritten version current again, by committing its content as
    /// a new version. Nothing is lost by it: what was current until now becomes
    /// an overwritten version itself.
    ///
    /// No bytes move, so the call is quick. It checks that every chunk is
    /// present but not that it is intact; read the version first
    /// ([`EngineReader::read_plan_of`]) where that matters.
    ///
    /// `None` if `name` is not live or has no such older version.
    pub fn restore_version(&mut self, name: &str, version: u64) -> Result<Option<Committed>> {
        let Some(old) = self.index.old_versions_of(name, Some(version))?.pop() else {
            return Ok(None);
        };
        let old = old.version;
        let Some(body) = self.index.body(&old.object_id, old.version)? else {
            return Err(Error::IndexCorrupt {
                detail: format!("version {version} of {name:?} has no manifest"),
            });
        };
        self.ensure_staged_resident(&body)?;
        let mut user_meta = self.index.user_meta(&old.object_id, old.version)?;
        // The key names the upload that wrote the old version, not this.
        user_meta.retain(|(key, _)| key != IDEMPOTENCY_META_KEY);
        let (object_id, next) = self.next_identity(name)?;
        let record = Record::ObjectCommit(ObjectCommit {
            object_id,
            name: name.to_string(),
            version: next,
            size: old.size,
            content_hash: old.content_hash,
            body,
            user_meta,
            created_at_unix_ms: now_unix_ms(),
            crypto_scheme: old.crypto_scheme,
        });
        let lsn = self.commit_record(&record, None)?;
        Ok(Some(Committed {
            object_id,
            name: name.to_string(),
            version: next,
            size: old.size,
            content_hash: old.content_hash,
            lsn,
            deduplicated: true,
        }))
    }

    fn restore_records_for_name(&self, name: &str, verify: bool) -> Result<Vec<Record>> {
        let mut records = Vec::new();
        for version in self.index.versions_of(name)? {
            if version.deleted_at_unix_ms.is_none() {
                continue;
            }
            if verify {
                self.verify_version_payload(&version.object_id, version.version)?;
            } else if let Some(body) = self.index.body(&version.object_id, version.version)? {
                self.ensure_staged_resident(&body)?;
            }
            records.push(Record::ObjectRestore(ObjectRestore {
                object_id: version.object_id,
                name: version.name,
                version: version.version,
                restored_at_unix_ms: now_unix_ms(),
            }));
        }
        Ok(records)
    }

    fn purge_records_for_name(&self, name: &str) -> Result<Vec<Record>> {
        Ok(self
            .index
            .versions_of(name)?
            .into_iter()
            .filter(|version| version.deleted_at_unix_ms.is_some())
            .map(|version| {
                Record::ObjectPurge(ObjectPurge {
                    object_id: version.object_id,
                    name: version.name,
                    version: version.version,
                    purged_at_unix_ms: now_unix_ms(),
                })
            })
            .collect())
    }

    fn verify_version_payload(&self, object_id: &ObjectId, version: u64) -> Result<()> {
        let Some(body) = self.index.body(object_id, version)? else {
            return Err(Error::BlobMissing {
                hash: format!("object {version} manifest"),
            });
        };
        if let Body::Chunked(chunks) = body {
            for chunk in chunks {
                if !self.verify_blob(&chunk.hash)? {
                    return Err(Error::BlobMissing {
                        hash: chunk.hash.to_hex(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Append several records of one operation and force them all with a
    /// single fsync. Concurrent requests share fsyncs through
    /// [`Self::begin_group`] instead.
    pub fn commit_batch(&mut self, records: &[Record]) -> Result<Vec<Lsn>> {
        self.commit_records(records, None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedChunk {
    pub hash: Blake3,
    pub len: u32,
    pub pack_entry: Option<crate::index::PackEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadBody {
    Inline(Vec<u8>),
    Chunked(Vec<ResolvedChunk>),
}

impl From<crate::index::PlannedBody> for ReadBody {
    fn from(body: crate::index::PlannedBody) -> Self {
        match body {
            crate::index::PlannedBody::Inline(bytes) => ReadBody::Inline(bytes),
            crate::index::PlannedBody::Chunked(chunks) => ReadBody::Chunked(
                chunks
                    .into_iter()
                    .map(|(hash, len, pack_entry)| ResolvedChunk {
                        hash,
                        len,
                        pack_entry,
                    })
                    .collect(),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadPlan {
    pub head: ObjectVersion,
    pub body: ReadBody,
}

impl ReadPlan {
    /// How many bytes of the object `chunk` holds.
    pub fn plain_len(&self, chunk: &ResolvedChunk) -> u64 {
        let overhead = match self.head.crypto_scheme {
            1 => crate::crypto::CRYPTO_OVERHEAD as u64,
            _ => 0,
        };
        u64::from(chunk.len).saturating_sub(overhead)
    }
}

/// Standalone concurrent blob reader that streams verified chunks without
/// holding the engine or database lock.
#[derive(Clone, Debug)]
pub struct BlobReader {
    blobs_dir: PathBuf,
    packs_dir: PathBuf,
    crypto: Option<crate::crypto::CryptoSuite>,
    /// Lets a detached plan find a chunk that packing or pack compaction
    /// moved after the plan was resolved.
    index_path: Option<PathBuf>,
    reader_pool: Option<Arc<ReaderPool>>,
}

impl BlobReader {
    pub fn new(
        blobs_dir: impl Into<PathBuf>,
        packs_dir: impl Into<PathBuf>,
        crypto: Option<crate::crypto::CryptoSuite>,
    ) -> Self {
        Self {
            blobs_dir: blobs_dir.into(),
            packs_dir: packs_dir.into(),
            crypto,
            index_path: None,
            reader_pool: None,
        }
    }

    /// Re-resolve relocated chunks through this index when a plan's recorded
    /// location has gone away.
    pub fn with_index(mut self, index_path: impl Into<PathBuf>) -> Self {
        self.index_path = Some(index_path.into());
        self
    }

    pub(crate) fn with_reader_pool(mut self, pool: Arc<ReaderPool>) -> Self {
        self.reader_pool = Some(pool);
        self
    }

    /// Fetch one chunk of a plan, verified against its hash.
    ///
    /// Chunks are immutable, but their physical location is not: packing
    /// unlinks loose copies and pack compaction rewrites packs while a
    /// detached plan may still name the old place. When the planned location
    /// is gone, the current one is looked up and verified again. Only absence
    /// triggers this; a copy that exists and fails verification is reported.
    pub fn fetch_chunk(&self, chunk: &ResolvedChunk) -> Result<Vec<u8>> {
        match self.fetch_planned(chunk) {
            Err(error) if is_absent(&error) => match self.fetch_relocated(chunk)? {
                Some(bytes) => Ok(bytes),
                None => Err(error),
            },
            other => other,
        }
    }

    fn fetch_relocated(&self, chunk: &ResolvedChunk) -> Result<Option<Vec<u8>>> {
        let Some(index_path) = &self.index_path else {
            return Ok(None);
        };
        let hex = chunk.hash.to_hex();
        let path = self.blobs_dir.join(&hex[0..2]).join(&hex[2..4]).join(&hex);
        match std::fs::read(&path) {
            Ok(bytes) if Blake3::of(&bytes) == chunk.hash => return Ok(Some(bytes)),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io(&path, e)),
        }
        let current = match &self.reader_pool {
            Some(pool) => pool.lease(index_path)?.pack_entry(&chunk.hash)?,
            None => crate::index::IndexReader::open(index_path)?.pack_entry(&chunk.hash)?,
        };
        match current {
            Some(entry) if Some(&entry) != chunk.pack_entry.as_ref() => {
                crate::pack::read_pack_blob(
                    &self.packs_dir,
                    &entry.pack_id,
                    entry.offset,
                    entry.len,
                    &chunk.hash,
                )
                .map(Some)
            }
            _ => Ok(None),
        }
    }

    fn fetch_planned(&self, chunk: &ResolvedChunk) -> Result<Vec<u8>> {
        if let Some(entry) = &chunk.pack_entry {
            match crate::pack::read_pack_blob(
                &self.packs_dir,
                &entry.pack_id,
                entry.offset,
                entry.len,
                &chunk.hash,
            ) {
                Ok(bytes) => return Ok(bytes),
                Err(pack_err) => {
                    // A freshly repaired loose blob can coexist briefly with a
                    // stale packed index entry; fall back to loose if valid.
                    let hex = chunk.hash.to_hex();
                    let path = self.blobs_dir.join(&hex[0..2]).join(&hex[2..4]).join(&hex);
                    if let Ok(bytes) = std::fs::read(&path) {
                        if Blake3::of(&bytes) == chunk.hash {
                            return Ok(bytes);
                        }
                    }
                    return Err(pack_err);
                }
            }
        }

        let hex = chunk.hash.to_hex();
        let path = self.blobs_dir.join(&hex[0..2]).join(&hex[2..4]).join(&hex);
        match std::fs::read(&path) {
            Ok(bytes) => {
                let actual = Blake3::of(&bytes);
                if actual == chunk.hash {
                    Ok(bytes)
                } else {
                    Err(Error::BlobCorrupt {
                        path,
                        expected: hex,
                        actual: actual.to_hex(),
                    })
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(Error::BlobMissing { hash: hex })
            }
            Err(e) => Err(Error::io(&path, e)),
        }
    }

    /// Recover an inline body's plaintext and prove it against the manifest's
    /// content hash before any of it reaches a caller.
    ///
    /// Inline bodies are served from the derived index, which SQLite's own
    /// structural checks do not authenticate. A damaged cached copy must fail
    /// the read; rebuilding the index restores the journal's bytes.
    fn verified_inline<'a>(
        &self,
        plan: &ReadPlan,
        bytes: &'a [u8],
    ) -> Result<std::borrow::Cow<'a, [u8]>> {
        let plain = if plan.head.crypto_scheme == 1 {
            let c = self.crypto.as_ref().ok_or(Error::KeyRequired)?;
            std::borrow::Cow::Owned(c.decrypt_inline(bytes)?)
        } else {
            std::borrow::Cow::Borrowed(bytes)
        };
        let actual = Blake3::of(&plain);
        if actual != plan.head.content_hash {
            return Err(Error::ChecksumMismatch {
                expected: plan.head.content_hash.to_hex(),
                actual: actual.to_hex(),
            });
        }
        Ok(plain)
    }

    /// Verify and return owned bytes directly if `plan` is inline, or `Ok(None)` if chunked.
    /// Lets HTTP callers serve small inline objects without spawning a streaming task/channel.
    pub fn resolve_inline(&self, plan: &ReadPlan) -> Result<Option<Vec<u8>>> {
        if plan.head.crypto_scheme == 1 && self.crypto.is_none() {
            return Err(Error::KeyRequired);
        }
        match &plan.body {
            ReadBody::Inline(bytes) => Ok(Some(self.verified_inline(plan, bytes)?.into_owned())),
            ReadBody::Chunked(_) => Ok(None),
        }
    }

    /// Stream verified owned chunks to `sink` with zero extra copies.
    /// Every chunk is BLAKE3-verified (and AEAD-decrypted if encrypted) before reaching `sink`.
    pub fn stream_owned_chunks<F>(&self, plan: &ReadPlan, mut sink: F) -> Result<u64>
    where
        F: FnMut(Vec<u8>) -> std::io::Result<()>,
    {
        if plan.head.crypto_scheme == 1 && self.crypto.is_none() {
            return Err(Error::KeyRequired);
        }

        match &plan.body {
            ReadBody::Inline(bytes) => {
                let plain = self.verified_inline(plan, bytes)?.into_owned();
                let len = plain.len() as u64;
                if len > 0 {
                    sink(plain).map_err(Error::Stream)?;
                }
                Ok(len)
            }
            ReadBody::Chunked(chunks) => {
                let mut total = 0u64;
                for chunk in chunks {
                    let plain = self.plain_chunk(plan, chunk)?;
                    let len = plain.len() as u64;
                    if len > 0 {
                        sink(plain).map_err(Error::Stream)?;
                    }
                    total += len;
                }
                Ok(total)
            }
        }
    }

    /// Fetch one chunk of `plan` as the client is to see it: verified against
    /// its hash and, in an encrypted vault, decrypted.
    pub fn plain_chunk(&self, plan: &ReadPlan, chunk: &ResolvedChunk) -> Result<Vec<u8>> {
        let bytes = self.fetch_chunk(chunk)?;
        if bytes.len() as u64 != u64::from(chunk.len) {
            return Err(Error::ChunkLenMismatch {
                hash: chunk.hash.to_hex(),
                expected: u64::from(chunk.len),
                actual: bytes.len() as u64,
            });
        }
        if plan.head.crypto_scheme == 1 {
            let c = self.crypto.as_ref().ok_or(Error::KeyRequired)?;
            return c.decrypt_chunk_in_place(bytes);
        }
        Ok(bytes)
    }

    /// Stream an inclusive byte range `[start, end]` as verified owned slices.
    pub fn stream_range_owned_chunks<F>(
        &self,
        plan: &ReadPlan,
        start: u64,
        end: u64,
        mut sink: F,
    ) -> Result<u64>
    where
        F: FnMut(Vec<u8>) -> std::io::Result<()>,
    {
        if plan.head.crypto_scheme == 1 && self.crypto.is_none() {
            return Err(Error::KeyRequired);
        }
        if start > end {
            return Ok(0);
        }

        match &plan.body {
            ReadBody::Inline(bytes) => {
                let plain = self.verified_inline(plan, bytes)?;
                if start >= plain.len() as u64 {
                    return Ok(0);
                }
                let end_bounded = std::cmp::min(end as usize, plain.len().saturating_sub(1));
                let slice = plain[start as usize..=end_bounded].to_vec();
                let len = slice.len() as u64;
                if len > 0 {
                    sink(slice).map_err(Error::Stream)?;
                }
                Ok(len)
            }
            ReadBody::Chunked(chunks) => {
                let mut offset = 0u64;
                let mut total_written = 0u64;
                for chunk in chunks {
                    let chunk_len = plan.plain_len(chunk);
                    let chunk_start = offset;
                    let chunk_end = offset + chunk_len.saturating_sub(1);
                    offset += chunk_len;

                    if chunk_len == 0 || chunk_end < start {
                        continue;
                    }
                    if chunk_start > end {
                        break;
                    }

                    let mut plain = self.plain_chunk(plan, chunk)?;

                    let slice_start = if start > chunk_start {
                        (start - chunk_start) as usize
                    } else {
                        0
                    };
                    let slice_end = if end < chunk_end {
                        (end - chunk_start) as usize
                    } else {
                        plain.len().saturating_sub(1)
                    };

                    if slice_start <= slice_end && slice_start < plain.len() {
                        let out_len = slice_end - slice_start + 1;
                        if slice_start > 0 {
                            plain.copy_within(slice_start..=slice_end, 0);
                        }
                        plain.truncate(out_len);
                        sink(plain).map_err(Error::Stream)?;
                        total_written += out_len as u64;
                    }
                }
                Ok(total_written)
            }
        }
    }

    pub fn stream<W: Write>(&self, plan: &ReadPlan, out: &mut W) -> Result<u64> {
        self.stream_owned_chunks(plan, |chunk| out.write_all(&chunk))
    }

    pub fn stream_range<W: Write>(
        &self,
        plan: &ReadPlan,
        start: u64,
        end: u64,
        out: &mut W,
    ) -> Result<u64> {
        self.stream_range_owned_chunks(plan, start, end, |chunk| out.write_all(&chunk))
    }
}

/// Detached reader for metadata queries and blob reads.
///
/// In SQLite WAL mode, any number of readers can query concurrently alongside
/// the single writer without holding locks or blocking writers.
#[derive(Clone)]
pub struct EngineReader {
    index_path: PathBuf,
    blobs_dir: PathBuf,
    packs_dir: PathBuf,
    crypto: Option<CryptoSuite>,
    node_id: NodeId,
    /// Idle read connections shared by every clone of this reader. Opening a
    /// connection costs a file open and three pragmas, which dominated small
    /// metadata requests; leasing one is a mutex and a pop.
    pool: Arc<ReaderPool>,
}

/// Bounded set of idle read-only index connections.
pub(crate) struct ReaderPool {
    idle: std::sync::Mutex<Vec<crate::index::IndexReader>>,
}

impl std::fmt::Debug for ReaderPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReaderPool")
    }
}

/// Idle connections kept per reader family. Callers beyond this open a
/// connection and close it when done, so concurrency is never limited here.
const READER_POOL_IDLE: usize = 8;

impl ReaderPool {
    pub(crate) fn new() -> Self {
        Self {
            idle: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn take(&self) -> Option<crate::index::IndexReader> {
        self.idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
    }

    fn give_back(&self, reader: crate::index::IndexReader) {
        let mut idle = self
            .idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if idle.len() < READER_POOL_IDLE {
            idle.push(reader);
        }
    }

    pub(crate) fn lease(self: &Arc<Self>, index_path: &Path) -> Result<PooledIndexReader> {
        let reader = match self.take() {
            Some(reader) => reader,
            None => crate::index::IndexReader::open(index_path)?,
        };
        Ok(PooledIndexReader {
            reader: Some(reader),
            pool: self.clone(),
        })
    }
}

/// A leased read connection, returned to its pool when dropped. Holds no
/// transaction between statements, so it never pins an old WAL snapshot.
pub struct PooledIndexReader {
    reader: Option<crate::index::IndexReader>,
    pool: Arc<ReaderPool>,
}

impl std::ops::Deref for PooledIndexReader {
    type Target = crate::index::IndexReader;

    fn deref(&self) -> &Self::Target {
        // Present from construction until drop.
        self.reader
            .as_ref()
            .unwrap_or_else(|| unreachable!("a leased reader is present until drop"))
    }
}

impl Drop for PooledIndexReader {
    fn drop(&mut self) {
        if let Some(reader) = self.reader.take() {
            self.pool.give_back(reader);
        }
    }
}

impl EngineReader {
    pub fn new(
        index_path: PathBuf,
        blobs_dir: PathBuf,
        packs_dir: PathBuf,
        crypto: Option<CryptoSuite>,
        node_id: NodeId,
    ) -> Self {
        Self::with_pool(
            index_path,
            blobs_dir,
            packs_dir,
            crypto,
            node_id,
            Arc::new(ReaderPool::new()),
        )
    }

    pub(crate) fn with_pool(
        index_path: PathBuf,
        blobs_dir: PathBuf,
        packs_dir: PathBuf,
        crypto: Option<CryptoSuite>,
        node_id: NodeId,
        pool: Arc<ReaderPool>,
    ) -> Self {
        EngineReader {
            index_path,
            blobs_dir,
            packs_dir,
            crypto,
            node_id,
            pool,
        }
    }

    /// Lease a read-only index connection from this reader's pool.
    pub fn index_reader(&self) -> Result<PooledIndexReader> {
        self.pool.lease(&self.index_path)
    }

    pub fn blob_reader(&self) -> BlobReader {
        BlobReader::new(&self.blobs_dir, &self.packs_dir, self.crypto.clone())
            .with_index(&self.index_path)
            .with_reader_pool(self.pool.clone())
    }

    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    pub fn read_plan(&self, name: &str) -> Result<Option<ReadPlan>> {
        let index = self.index_reader()?;
        let Some(head) = index.head(name)? else {
            return Ok(None);
        };
        let Some(body) = index.planned_body(&head.object_id, head.version)? else {
            return Ok(None);
        };
        let read_body = ReadBody::from(body);

        Ok(Some(ReadPlan {
            head,
            body: read_body,
        }))
    }

    /// Like [`Self::read_plan`] for one version of a live object: its head or
    /// an overwritten one. `None` for a version that is gone or in Trash.
    pub fn read_plan_of(&self, name: &str, version: u64) -> Result<Option<ReadPlan>> {
        let index = self.index_reader()?;
        let Some(head) = index.live_version(name, version)? else {
            return Ok(None);
        };
        let Some(body) = index.planned_body(&head.object_id, head.version)? else {
            return Ok(None);
        };
        Ok(Some(ReadPlan {
            head,
            body: body.into(),
        }))
    }

    /// Read everything Trash holds under `names` in full and fail on the first
    /// payload that is damaged or missing.
    pub fn verify_trash(&self, names: &[String]) -> Result<()> {
        let blobs = self.blob_reader();
        for name in names {
            let versions = self.index_reader()?.versions_of(name)?;
            for head in versions {
                if head.deleted_at_unix_ms.is_none() {
                    continue;
                }
                let body = self
                    .index_reader()?
                    .planned_body(&head.object_id, head.version)?;
                // Gone if it was purged since.
                if let Some(body) = body {
                    let body = body.into();
                    blobs.stream_owned_chunks(&ReadPlan { head, body }, |_| Ok(()))?;
                }
            }
        }
        Ok(())
    }

    pub fn live_version(&self, name: &str, version: u64) -> Result<Option<ObjectVersion>> {
        self.index_reader()?.live_version(name, version)
    }

    /// Overwritten versions of `name`, newest first, below `before` if given.
    pub fn old_versions(
        &self,
        name: &str,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<OldVersion>> {
        self.index_reader()?.old_versions(name, before, limit)
    }

    pub fn old_version_usage(&self, prefix: &str) -> Result<u64> {
        self.index_reader()?.old_version_usage(prefix)
    }

    pub fn head(&self, name: &str) -> Result<Option<ObjectVersion>> {
        self.index_reader()?.head(name)
    }

    pub fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        self.index_reader()?.list(prefix, after, limit)
    }

    pub fn list_details(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ObjectVersion>> {
        self.index_reader()?.list_details(prefix, after, limit)
    }

    pub fn list_trash(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ObjectVersion>> {
        self.index_reader()?.list_trash(prefix, after, limit)
    }

    pub fn logical_usage(&self, prefix: &str) -> Result<u64> {
        self.index_reader()?.logical_usage(prefix)
    }

    pub fn last_applied_lsn(&self) -> Result<Option<Lsn>> {
        self.index_reader()?.last_applied_lsn()
    }

    pub fn next_lsn(&self) -> Result<Lsn> {
        self.index_reader()?.next_lsn()
    }

    pub fn integrity_check(&self, quick: bool) -> Result<String> {
        self.index_reader()?.integrity_check(quick)
    }

    pub fn stats(&self) -> Result<IndexStats> {
        self.index_reader()?.stats()
    }

    /// Return physical capacity telemetry for the filesystem containing the
    /// vault. The call is read-only and does not participate in the journal
    /// commit protocol.
    pub fn volume_stats(&self) -> Result<VolumeStats> {
        let stats = fs4::statvfs(&self.index_path).map_err(|e| Error::io(&self.index_path, e))?;
        let capacity_bytes = stats.total_space();
        let available_bytes = stats.available_space();
        Ok(VolumeStats {
            capacity_bytes,
            available_bytes,
            used_bytes: capacity_bytes.saturating_sub(available_bytes),
        })
    }

    pub fn config(&self, key: &str) -> Result<Option<String>> {
        self.index_reader()?.config(key)
    }

    pub fn config_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        self.index_reader()?.config_prefix(prefix)
    }

    pub fn embeddings_for_hashes(
        &self,
        hashes: &[Blake3],
        model: &str,
        dim: u32,
    ) -> Result<std::collections::HashMap<Blake3, Vec<f32>>> {
        self.index_reader()?
            .embeddings_for_hashes(hashes, model, dim)
    }

    /// Visit every vector of `model` with `dim` dimensions, whoever owns the
    /// content.
    pub fn for_each_embedding(
        &self,
        model: &str,
        dim: u32,
        visit: impl FnMut(Blake3, &[f32]),
    ) -> Result<()> {
        self.index_reader()?.for_each_embedding(model, dim, visit)
    }

    /// Every content that `model` gave this smart tag, whoever owns it.
    pub fn hashes_with_tag(
        &self,
        model: &str,
        tag: &str,
    ) -> Result<std::collections::HashSet<Blake3>> {
        self.index_reader()?.hashes_with_tag(model, tag)
    }

    pub fn tags_for_hashes(
        &self,
        hashes: &[Blake3],
        model: &str,
    ) -> Result<std::collections::HashMap<Blake3, Vec<String>>> {
        self.index_reader()?.tags_for_hashes(hashes, model)
    }

    pub fn unindexed_live_objects(
        &self,
        model: &str,
        dim: u32,
        limit: usize,
    ) -> Result<Vec<ObjectVersion>> {
        self.index_reader()?
            .unindexed_live_objects(model, dim, limit)
    }

    /// `(indexed, total, tags)` of the distinct live contents under `prefix`.
    pub fn embedding_stats(
        &self,
        prefix: &str,
        model: &str,
        dim: u32,
    ) -> Result<(u64, u64, Vec<String>)> {
        self.index_reader()?.embedding_stats(prefix, model, dim)
    }

    /// Distinct live photos not yet scanned for faces by `model`, newest first.
    pub fn unscanned_live_photos(&self, model: &str, limit: usize) -> Result<Vec<ObjectVersion>> {
        self.index_reader()?.unscanned_live_photos(model, limit)
    }

    /// Photos committed at `from_lsn` or later whose date has not been read yet.
    /// See [`crate::IndexReader::undated_photos`].
    pub fn undated_photos(&self, from_lsn: Lsn, limit: usize) -> Result<Vec<ObjectVersion>> {
        self.index_reader()?.undated_photos(from_lsn, limit)
    }

    /// When each photo was taken, `None` if it has no date. Photos not read yet
    /// are missing.
    pub fn photo_dates(
        &self,
        hashes: &[Blake3],
    ) -> Result<std::collections::HashMap<Blake3, Option<String>>> {
        self.index_reader()?.photo_dates(hashes)
    }

    /// Photos with a derived date that no object version has any more.
    pub fn dead_photo_dates(&self) -> Result<Vec<Blake3>> {
        self.index_reader()?.dead_photo_dates()
    }

    /// Derived face data whose photo is no longer live.
    pub fn dead_faces(&self) -> Result<DeadFaces> {
        self.index_reader()?.dead_faces()
    }

    /// Faces recorded for one photo, or `None` if `model` has not scanned it.
    pub fn faces_for_hash(&self, content_hash: Blake3, model: &str) -> Result<Option<Vec<Face>>> {
        self.index_reader()?.faces_for_hash(content_hash, model)
    }

    /// One account's scanned photos not yet compared with its named people.
    pub fn unmatched_photos(&self, owner: &str, model: &str) -> Result<Vec<Blake3>> {
        self.index_reader()?.unmatched_photos(owner, model)
    }

    /// Visit every face in the account's already compared photos.
    pub fn for_each_matched_face(
        &self,
        owner: &str,
        model: &str,
        visit: impl FnMut(Blake3, u32, &[f32]),
    ) -> Result<()> {
        self.index_reader()?
            .for_each_matched_face(owner, model, visit)
    }

    /// What each person's matches were last computed from.
    pub fn matched_people(&self, owner: &str, model: &str) -> Result<Vec<(String, Blake3)>> {
        self.index_reader()?.matched_people(owner, model)
    }

    /// Every match currently recorded for one person.
    pub fn person_matches(&self, owner: &str, model: &str, person: &str) -> Result<Vec<FaceMatch>> {
        self.index_reader()?.person_matches(owner, model, person)
    }

    /// `(face seq, person, score)` for one photo, best match first.
    pub fn photo_matches(
        &self,
        owner: &str,
        model: &str,
        content_hash: Blake3,
    ) -> Result<Vec<(u32, String, f32)>> {
        self.index_reader()?
            .photo_matches(owner, model, content_hash)
    }

    /// One entry per person with at least one live photo in the account.
    pub fn people_photos(&self, owner: &str, model: &str) -> Result<Vec<PersonPhotos>> {
        self.index_reader()?.people_photos(owner, model)
    }

    /// One page of the live objects under `prefix`, by name or newest first.
    /// See [`crate::IndexReader::list_page`].
    pub fn list_page(
        &self,
        prefix: &str,
        cursor: &ListCursor,
        limit: usize,
    ) -> Result<Vec<Listed>> {
        self.index_reader()?.list_page(prefix, cursor, limit)
    }

    /// Like [`EngineReader::list_page`], with only the photos `person`, given as
    /// owner, model and person id, is in.
    pub fn list_person_page(
        &self,
        person: (&str, &str, &str),
        prefix: &str,
        cursor: &ListCursor,
        limit: usize,
    ) -> Result<Vec<Listed>> {
        self.index_reader()?
            .list_person_page(person, prefix, cursor, limit)
    }

    /// Node-wide face indexing progress for `model`.
    pub fn face_stats(&self, model: &str) -> Result<FaceStats> {
        self.index_reader()?.face_stats(model)
    }
}

impl<D: Durability + Clone, C: Chunker> Engine<D, C> {
    /// Return a detached reader for concurrent non-blocking metadata lookups.
    pub fn reader(&self) -> EngineReader {
        EngineReader::with_pool(
            self.layout.index(),
            self.blobs.root().to_path_buf(),
            self.layout.packs(),
            self.crypto.clone(),
            self.node_id,
            self.reader_pool.clone(),
        )
    }

    /// Return a thread-safe blob reader that streams verified blobs without holding the engine lock.
    pub fn blob_reader(&self) -> BlobReader {
        BlobReader::new(self.blobs.root(), self.layout.packs(), self.crypto.clone())
            .with_index(self.layout.index())
            .with_reader_pool(self.reader_pool.clone())
    }

    /// Resolve an object's manifest and pack entries into a detached ReadPlan.
    pub fn read_plan(&self, name: &str) -> Result<Option<ReadPlan>> {
        let Some(head) = self.index.head(name)? else {
            return Ok(None);
        };
        let Some(body) = self.index.planned_body(&head.object_id, head.version)? else {
            return Ok(None);
        };
        let read_body = ReadBody::from(body);

        Ok(Some(ReadPlan {
            head,
            body: read_body,
        }))
    }

    /// Stream the live version of a name. Returns the byte count, or `None` if
    /// there is no live version.
    pub fn get<W: Write>(&self, name: &str, out: &mut W) -> Result<Option<u64>> {
        let Some(plan) = self.read_plan(name)? else {
            return Ok(None);
        };
        Ok(Some(self.blob_reader().stream(&plan, out)?))
    }

    /// Stream a byte subrange [start, end] (inclusive) of the live version of a name.
    /// Returns the number of bytes written, or `None` if there is no live version.
    pub fn get_range<W: Write>(
        &self,
        name: &str,
        start: u64,
        end: u64,
        out: &mut W,
    ) -> Result<Option<u64>> {
        let Some(plan) = self.read_plan(name)? else {
            return Ok(None);
        };
        Ok(Some(
            self.blob_reader().stream_range(&plan, start, end, out)?,
        ))
    }

    /// Read an individual raw chunk from the blob store or packfiles by hash.
    pub fn read_blob<W: Write>(&self, hash: &Blake3, out: &mut W) -> Result<Option<u64>> {
        if self.blobs.contains(hash) {
            match self.blobs.read_blob(hash, out) {
                Ok(result) => return Ok(result),
                Err(Error::BlobCorrupt { .. }) if self.index.pack_entry(hash)?.is_some() => {
                    // A repaired loose copy and an old packed copy can overlap
                    // during recovery. Only fall back after the loose reader
                    // verified that it emitted no bytes.
                }
                Err(e) => return Err(e),
            }
        }
        if let Some(entry) = self.index.pack_entry(hash)? {
            let bytes = crate::pack::read_pack_blob(
                &self.layout.packs(),
                &entry.pack_id,
                entry.offset,
                entry.len,
                hash,
            )?;
            out.write_all(&bytes).map_err(Error::Stream)?;
            return Ok(Some(bytes.len() as u64));
        }
        Ok(None)
    }

    /// Verify that a raw chunk is present and authentic without exposing any
    /// bytes to a caller. This is the gate used by replication before metadata
    /// is appended to the follower journal.
    pub fn verify_blob(&self, hash: &Blake3) -> Result<bool> {
        match self.blobs.verify(hash)? {
            Verification::Ok { .. } => return Ok(true),
            Verification::Corrupt {
                expected, actual, ..
            } => {
                return Err(Error::BlobCorrupt {
                    path: self.blobs.path_for(hash),
                    expected: expected.to_hex(),
                    actual: actual.to_hex(),
                });
            }
            Verification::Missing => {}
        }
        if let Some(entry) = self.index.pack_entry(hash)? {
            let _ = crate::pack::read_pack_blob(
                &self.layout.packs(),
                &entry.pack_id,
                entry.offset,
                entry.len,
                hash,
            )?;
            return Ok(true);
        }
        Ok(false)
    }

    /// The first retained journal LSN. A follower below this floor must do a
    /// full resync; returning an empty batch would silently create a gap.
    pub fn journal_history_floor(&self) -> Result<Lsn> {
        Ok(
            crate::journal::replay::list_segments(&self.layout.journal())?
                .first()
                .map_or(self.next_lsn(), |segment| segment.first_lsn),
        )
    }

    /// Pack loose small blobs into append-only `.pack` container files (capped
    /// at 64 MiB per packfile).
    ///
    /// Consolidates blobs <= `max_blob_size` (e.g. 256 KiB) into `blobs/packs/<pack_id>.pack`,
    /// indexes them in SQLite `pack_entries`, and safely reclaims directory inodes.
    pub fn pack_small_blobs(&mut self, max_blob_size: u64) -> Result<PackStats> {
        const MAX_PACK_BYTES: u64 = 64 * 1024 * 1024;

        self.ensure_maintenance_allowed("packing")?;
        let mut stats = PackStats::default();
        let mut candidates = Vec::new();

        self.blobs.for_each_blob(|hash, len| {
            if len <= max_blob_size && len > 0 {
                candidates.push((hash, len));
            }
            Ok(())
        })?;

        let mut to_pack = Vec::new();
        let mut redundant_loose = Vec::new();
        for (hash, _len) in candidates {
            match self.index.pack_entry(&hash)? {
                Some(entry) => {
                    let valid = crate::pack::read_pack_blob(
                        &self.layout.packs(),
                        &entry.pack_id,
                        entry.offset,
                        entry.len,
                        &hash,
                    )
                    .is_ok();
                    if valid {
                        // Already packed and verified just now: the loose
                        // copy is redundant (left by a re-upload or an
                        // interrupted pass). Readers fall back to the pack.
                        redundant_loose.push(hash);
                    } else {
                        // pack_entries is derived state. A stale row must not
                        // hide a valid loose resident from the packer.
                        self.index.remove_pack_entry(&hash)?;
                        to_pack.push(hash);
                    }
                }
                None => to_pack.push(hash),
            }
        }

        if !redundant_loose.is_empty() {
            let mut dirs = std::collections::HashSet::new();
            for hash in redundant_loose {
                if let Some(parent) = self.blobs.remove_unsynced(&hash)? {
                    dirs.insert(parent);
                }
            }
            for dir in dirs {
                self.blobs.sync_dir(&dir)?;
            }
        }

        if to_pack.is_empty() {
            return Ok(stats);
        }

        self.durability
            .create_dir_all(&self.layout.packs())
            .map_err(|e| Error::io(self.layout.packs(), e))?;

        let mut pending_idx = 0usize;
        while pending_idx < to_pack.len() {
            let pack_id = format!("pack_{}", new_session_id()?);
            let mut writer = crate::pack::PackWriter::create(&self.layout.packs(), &pack_id)?;
            let mut loose_to_remove = Vec::new();

            while pending_idx < to_pack.len() {
                let hash = &to_pack[pending_idx];
                let bytes = self.blobs.get(hash)?;
                if !loose_to_remove.is_empty()
                    && writer.bytes_written() + crate::pack::entry_size(bytes.len() as u32)
                        > MAX_PACK_BYTES
                {
                    break;
                }
                writer.append(hash, &bytes)?;
                stats.blobs_packed += 1;
                stats.bytes_packed += bytes.len() as u64;
                loose_to_remove.push(*hash);
                pending_idx += 1;
            }

            let entries = writer.finish_with(&self.durability)?;
            self.durability
                .sync_dir(&self.layout.packs())
                .map_err(|e| Error::io(self.layout.packs(), e))?;
            crate::failpoint!("pack.after_write");
            self.index.insert_pack_entries(&entries)?;
            crate::failpoint!("pack.after_index_insert");
            stats.packs_created += 1;

            crate::failpoint!("pack.before_loose_unlink");
            // Safely remove loose blobs now that the pack is durable and indexed,
            // syncing each touched fan-out directory once instead of per blob.
            let mut dirty_dirs = std::collections::HashSet::new();
            for hash in loose_to_remove {
                if let Ok(Some(parent)) = self.blobs.remove_unsynced(&hash) {
                    dirty_dirs.insert(parent);
                }
            }
            for dir in dirty_dirs {
                let _ = self.blobs.sync_dir(&dir);
            }
        }

        Ok(stats)
    }

    /// Atomically repair a damaged blob chunk from verified peer bytes.
    pub fn repair_blob(&mut self, hash: &Blake3, bytes: &[u8]) -> Result<()> {
        self.blobs.repair_blob(hash, bytes)?;
        // A repaired loose copy must win over a stale pack entry. The loose
        // copy is durable before this derived-index cleanup occurs, so a crash
        // in between remains readable through BlobReader's loose fallback.
        if self.index.pack_entry(hash)?.is_some() {
            self.index.remove_pack_entry(hash)?;
        }
        Ok(())
    }

    /// Read historical journal records starting from `from_lsn` up to `limit` records.
    ///
    /// Segments that end before `from_lsn` are not opened. Each segment ends
    /// where the next begins, so the cost is one partial segment plus the
    /// records returned, not the whole retained history.
    pub fn read_records_from(&self, from_lsn: u64, limit: usize) -> Result<Vec<(u64, Record)>> {
        let all_segments = crate::journal::replay::list_segments(&self.layout.journal())?;
        let mut results = Vec::new();

        for (position, segment_info) in all_segments.iter().enumerate() {
            if results.len() >= limit {
                break;
            }
            if all_segments
                .get(position + 1)
                .is_some_and(|next| next.first_lsn <= from_lsn)
            {
                continue;
            }

            let mut header_buf = [0u8; crate::journal::SEGMENT_HEADER_LEN];
            let mut file =
                File::open(&segment_info.path).map_err(|e| Error::io(&segment_info.path, e))?;
            let file_len = file
                .metadata()
                .map_err(|e| Error::io(&segment_info.path, e))?
                .len();
            file.read_exact(&mut header_buf)
                .map_err(|e| Error::io(&segment_info.path, e))?;
            let header = crate::journal::SegmentHeader::decode(&header_buf, &segment_info.path)?;

            let mut reader = std::io::BufReader::with_capacity(256 * 1024, file);
            let mut offset = crate::journal::SEGMENT_HEADER_LEN as u64;
            let mut current_lsn = header.first_lsn;
            let mut scratch = Vec::new();

            loop {
                let outcome = crate::journal::frame::read_frame(&mut reader, &mut scratch)
                    .map_err(Error::Stream)?;
                match outcome {
                    crate::journal::FrameOutcome::Record { kind, .. } => {
                        offset += crate::journal::frame::frame_len(scratch.len()) as u64;
                        if current_lsn >= from_lsn {
                            let record =
                                Record::decode(kind, &scratch, current_lsn)?.ok_or_else(|| {
                                    Error::UnknownCriticalKind {
                                        kind,
                                        lsn: current_lsn,
                                    }
                                })?;
                            results.push((current_lsn, record));
                            if results.len() >= limit {
                                break;
                            }
                        }
                        current_lsn += 1;
                    }
                    crate::journal::FrameOutcome::Incomplete => {
                        if offset < file_len {
                            return Err(Error::Decode {
                                lsn: current_lsn,
                                reason: "incomplete frame in journal history".to_string(),
                            });
                        }
                        break;
                    }
                    crate::journal::FrameOutcome::Corrupt(reason) => {
                        return Err(Error::Decode {
                            lsn: current_lsn,
                            reason: reason.to_string(),
                        });
                    }
                }
            }
        }

        Ok(results)
    }

    /// The journal record at `lsn`, or `None` if it is not yet written or is
    /// no longer retained.
    pub fn record_at(&self, lsn: u64) -> Result<Option<Record>> {
        if lsn >= self.next_lsn() {
            return Ok(None);
        }
        Ok(self
            .read_records_from(lsn, 1)?
            .pop()
            .and_then(|(found, record)| (found == lsn).then_some(record)))
    }

    /// Apply a replicated record from a primary node to the follower.
    ///
    /// Enforces:
    /// 1. Idempotency: a record at an LSN already held succeeds only if it is
    ///    identical to the local record there. Anything else means the nodes
    ///    have different histories, and acknowledging it would report data
    ///    this node does not have.
    /// 2. Data Before Metadata: all referenced chunks must exist in `blobs/`.
    /// 3. LSN Continuity: primary and follower LSNs must match 1:1.
    pub fn apply_replicated_record(&mut self, lsn: u64, record: &Record) -> Result<()> {
        let next_local = self.next_lsn();
        if lsn < next_local {
            return match self.record_at(lsn)? {
                Some(local) if local == *record => Ok(()),
                Some(_) => Err(Error::ReplicationDiverged {
                    lsn,
                    reason: "it differs from the local record",
                }),
                None => Err(Error::ReplicationDiverged {
                    lsn,
                    reason: "the local record is no longer retained",
                }),
            };
        }
        if lsn > next_local {
            return Err(Error::LsnGap {
                expected: next_local,
                got: lsn,
            });
        }

        record.validate_at(lsn)?;

        crate::failpoint!("replication.before_chunk_link");

        match record {
            Record::ObjectCommit(commit) => {
                if let Body::Chunked(chunks) = &commit.body {
                    for chunk_ref in chunks {
                        if !self.verify_blob(&chunk_ref.hash)? {
                            return Err(Error::BlobMissing {
                                hash: chunk_ref.hash.to_hex(),
                            });
                        }
                    }
                }
            }
            Record::ObjectRestore(restore) => {
                let Some(body) = self.index.body(&restore.object_id, restore.version)? else {
                    return Err(Error::BlobMissing {
                        hash: format!("object {} manifest", restore.version),
                    });
                };
                if let Body::Chunked(chunks) = body {
                    for chunk_ref in chunks {
                        if !self.verify_blob(&chunk_ref.hash)? {
                            return Err(Error::BlobMissing {
                                hash: chunk_ref.hash.to_hex(),
                            });
                        }
                    }
                }
            }
            _ => {}
        }

        crate::failpoint!("replication.after_chunk_link");

        self.ensure_index_current()?;
        let written_lsn = self.journal.append_replicated_record(lsn, record)?;
        self.journal.sync()?;

        crate::failpoint!("replication.after_journal_sync");

        if let Err(source) = self.index.apply(written_lsn, record) {
            return Err(Error::IndexBehind {
                lsn: written_lsn,
                source: Box::new(source),
            });
        }

        crate::failpoint!("replication.after_index_apply");

        Ok(())
    }

    /// Apply a contiguous batch of replicated records using one journal fsync
    /// and one SQLite index transaction.
    ///
    /// Durability contract: every referenced chunk is verified durable before
    /// any record is appended, every record is journaled and fsynced before
    /// `index.db` is updated, and replay remains idempotent.
    pub fn apply_replicated_batch(&mut self, records: &[(u64, Record)]) -> Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        if records.len() == 1 {
            self.apply_replicated_record(records[0].0, &records[0].1)?;
            return Ok(1);
        }

        // Handle any already-applied prefix with identical divergence checks.
        let mut start = 0usize;
        let next_local = self.next_lsn();
        while start < records.len() && records[start].0 < next_local {
            let (lsn, record) = &records[start];
            match self.record_at(*lsn)? {
                Some(local) if local == *record => {}
                Some(_) => {
                    return Err(Error::ReplicationDiverged {
                        lsn: *lsn,
                        reason: "it differs from the local record",
                    });
                }
                None => {
                    return Err(Error::ReplicationDiverged {
                        lsn: *lsn,
                        reason: "the local record is no longer retained",
                    });
                }
            }
            start += 1;
        }
        let pending = &records[start..];
        if pending.is_empty() {
            return Ok(records.len());
        }

        // If any record in the batch is an ObjectRestore (which looks up prior
        // manifests in the index), fall back to sequential per-record apply so
        // intra-batch commits + restores stay trivially exact.
        if pending
            .iter()
            .any(|(_, r)| matches!(r, Record::ObjectRestore(_)))
        {
            for (lsn, record) in pending {
                self.apply_replicated_record(*lsn, record)?;
            }
            return Ok(records.len());
        }

        // Validate contiguity, record invariants, and chunk residency (Data Before Metadata).
        let mut checked_chunks = std::collections::HashSet::new();
        for (expected, (lsn, record)) in (next_local..).zip(pending.iter()) {
            if *lsn != expected {
                return Err(Error::LsnGap {
                    expected,
                    got: *lsn,
                });
            }
            record.validate_at(*lsn)?;
            if let Record::ObjectCommit(commit) = record {
                if let Body::Chunked(chunks) = &commit.body {
                    for chunk_ref in chunks {
                        if checked_chunks.insert(chunk_ref.hash)
                            && !self.verify_blob(&chunk_ref.hash)?
                        {
                            return Err(Error::BlobMissing {
                                hash: chunk_ref.hash.to_hex(),
                            });
                        }
                    }
                }
            }
        }

        self.ensure_index_current()?;
        let mut last_lsn = next_local;
        for (lsn, record) in pending {
            last_lsn = self.journal.append_replicated_record(*lsn, record)?;
        }
        // Commit point: single fsync covers the entire batch.
        self.journal.sync()?;

        if let Err(source) = self.index.apply_record_batch(pending) {
            return Err(Error::IndexBehind {
                lsn: last_lsn,
                source: Box::new(source),
            });
        }
        Ok(records.len())
    }

    pub fn head(&self, name: &str) -> Result<Option<ObjectVersion>> {
        self.index.head(name)
    }

    pub fn versions(&self, name: &str) -> Result<Vec<ObjectVersion>> {
        self.index.versions_of(name)
    }

    pub fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        self.index.list(prefix, after, limit)
    }

    pub fn list_details(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ObjectVersion>> {
        self.index.list_details(prefix, after, limit)
    }

    /// Store a derived semantic embedding vector and optional zero-shot tags
    /// in the local SQLite index. Never writes to the journal.
    pub fn put_object_embedding(
        &mut self,
        content_hash: Blake3,
        model: &str,
        dim: u32,
        vec: &[f32],
        tags: &[(&str, f32)],
    ) -> Result<()> {
        let now = now_unix_ms();
        self.index
            .put_embedding(content_hash, model, dim, vec, now, tags)
    }

    /// Remove derived semantic embeddings and tags from the local SQLite index.
    pub fn clear_embeddings(&mut self, model: Option<&str>) -> Result<u64> {
        self.index.clear_embeddings(model)
    }

    /// Record the faces found in one photo in the derived index. Never writes
    /// to the journal; an empty slice marks the photo as scanned.
    pub fn put_faces(&mut self, content_hash: Blake3, model: &str, faces: &[Face]) -> Result<()> {
        self.index
            .put_faces(content_hash, model, faces, now_unix_ms())
    }

    /// Record when photos were taken in the derived index. Never writes to the
    /// journal; `None` marks a photo that was read and has no date.
    pub fn put_photo_dates(&mut self, dates: &[(Blake3, Option<String>)]) -> Result<()> {
        self.index.put_photo_dates(dates)
    }

    /// Drop the derived dates of those `photos` that no object version has any
    /// more. See [`EngineReader::dead_photo_dates`].
    pub fn prune_photo_dates(&mut self, photos: &[Blake3]) -> Result<()> {
        self.index.prune_photo_dates(photos)
    }

    /// Forget all derived face data for `model` so every photo is rescanned.
    pub fn clear_faces(&mut self, model: &str) -> Result<u64> {
        self.index.clear_faces(model)
    }

    /// Replace the derived person matches of one account's photos.
    pub fn put_photo_matches(
        &mut self,
        owner: &str,
        model: &str,
        photos: &[Blake3],
        matches: &[(String, FaceMatch)],
    ) -> Result<()> {
        self.index.put_photo_matches(owner, model, photos, matches)
    }

    /// Replace one person's derived matches.
    pub fn put_person_matches(
        &mut self,
        owner: &str,
        model: &str,
        person: &str,
        fingerprint: Blake3,
        matches: &[FaceMatch],
    ) -> Result<()> {
        self.index
            .put_person_matches(owner, model, person, fingerprint, matches)
    }

    /// Drop everything derived about one person.
    pub fn forget_person(&mut self, owner: &str, person: &str) -> Result<()> {
        self.index.forget_person(owner, person)
    }

    /// Drop the derived faces of those `photos` that are no longer live,
    /// returning the number of scans dropped. See [`EngineReader::dead_faces`].
    pub fn prune_faces(&mut self, photos: &[Blake3]) -> Result<u64> {
        self.index.prune_faces(photos)
    }

    /// Drop the derived person matches of those `(owner, photo)` pairs that are
    /// no longer live.
    pub fn prune_face_matches(&mut self, photos: &[(String, Blake3)]) -> Result<()> {
        self.index.prune_face_matches(photos)
    }

    pub fn sessions(&self) -> Result<Vec<Session>> {
        self.index.sessions()
    }

    pub fn session(&self, session_id: &str) -> Result<Option<Session>> {
        self.index.session(session_id)
    }

    pub fn session_chunks(&self, session_id: &str) -> Result<Vec<(u32, Blake3, u32)>> {
        self.index.session_chunks(session_id)
    }

    /// Create a new resumable upload session.
    pub fn create_upload_session(&mut self, name: &str) -> Result<String> {
        self.ensure_free_space()?;
        let scheme = self.write_scheme()?;
        let now = now_unix_ms();
        let session_id = new_session_id()?;
        self.index.create_session(&session_id, name, now)?;
        self.index.set_session_crypto_scheme(&session_id, scheme)?;
        Ok(session_id)
    }

    /// Stage a chunk for an in-flight upload session.
    pub fn stage_upload_chunk<R: Read>(
        &mut self,
        session_id: &str,
        seq: u32,
        reader: R,
    ) -> Result<(Blake3, u32)> {
        self.stage_upload_chunk_limited(session_id, seq, reader, u64::MAX)
    }

    /// Stage a bounded chunk only when the resulting session plaintext size
    /// fits the supplied budget. No logical write is committed by staging.
    pub fn stage_upload_chunk_limited<R: Read>(
        &mut self,
        session_id: &str,
        seq: u32,
        reader: R,
        max_size: u64,
    ) -> Result<(Blake3, u32)> {
        let stager = self.begin_stage_chunk(session_id, seq, max_size)?;
        let staged = stager.write(reader)?;
        self.record_staged_chunk(staged, max_size)
    }

    /// Admit one resumable chunk for staging outside the engine.
    ///
    /// The chunk is stored under the session's own encryption decision, made
    /// when the session was created, so a key configured or removed since
    /// cannot mix schemes within one session.
    pub fn begin_stage_chunk(
        &mut self,
        session_id: &str,
        seq: u32,
        max_size: u64,
    ) -> Result<ChunkStager<D>> {
        if seq >= MAX_OBJECT_CHUNKS {
            return Err(Error::TooManyChunks {
                max: MAX_OBJECT_CHUNKS,
            });
        }
        self.ensure_index_current()?;
        self.ensure_free_space()?;
        let scheme = self
            .index
            .session_crypto_scheme(session_id)?
            .ok_or_else(|| Error::SessionNotFound {
                session_id: session_id.to_string(),
            })?;
        let crypto = match scheme {
            0 => None,
            1 => Some(self.crypto.clone().ok_or(Error::KeyRequired)?),
            other => {
                return Err(Error::Crypto(format!(
                    "upload session uses unknown encryption scheme {other}"
                )))
            }
        };
        let base_size = self.session_size_excluding(session_id, seq, scheme)?;
        Ok(ChunkStager {
            blobs: self.blobs.clone(),
            crypto,
            context: self.staging_context(),
            session_id: session_id.to_string(),
            seq,
            base_size,
            max_size,
            max_chunk: crate::chunk::CHUNK_SIZE,
        })
    }

    /// Record a staged chunk in its session, re-checking under the engine
    /// that the session still exists and the size still fits `max_size`.
    /// Once recorded, the session row protects the chunk from collection.
    pub fn record_staged_chunk(
        &mut self,
        staged: StagedChunk,
        max_size: u64,
    ) -> Result<(Blake3, u32)> {
        let scheme = self
            .index
            .session_crypto_scheme(&staged.session_id)?
            .ok_or_else(|| Error::SessionNotFound {
                session_id: staged.session_id.clone(),
            })?;
        let size = self
            .session_size_excluding(&staged.session_id, staged.seq, scheme)?
            .saturating_add(staged.plain_len);
        if size > max_size {
            return Err(Error::ObjectTooLarge {
                size,
                max: max_size,
            });
        }
        self.index.record_session_chunk(
            &staged.session_id,
            staged.seq,
            &staged.hash,
            staged.len,
            now_unix_ms(),
        )?;
        Ok((staged.hash, staged.len))
    }

    /// Plaintext bytes staged in a session, not counting sequence `seq`.
    fn session_size_excluding(&self, session_id: &str, seq: u32, scheme: u8) -> Result<u64> {
        let overhead = crypto_overhead(scheme)?;
        let total = self.upload_session_size(session_id)?;
        let previous = match self.index.session_chunk_len(session_id, seq)? {
            Some(len) => u64::from(len).checked_sub(overhead).ok_or_else(|| {
                Error::Encode("session chunk is shorter than encryption overhead".to_string())
            })?,
            None => 0,
        };
        Ok(total.saturating_sub(previous))
    }

    /// Plaintext bytes currently staged in a disposable session. Encryption
    /// overhead is excluded so logical quota admission agrees with manifests.
    pub fn upload_session_size(&self, session_id: &str) -> Result<u64> {
        let scheme = self
            .index
            .session_crypto_scheme(session_id)?
            .ok_or_else(|| Error::SessionNotFound {
                session_id: session_id.to_string(),
            })?;
        let overhead = crypto_overhead(scheme)?;
        let (count, stored) = self.index.session_chunk_totals(session_id)?;
        let overheads = count
            .checked_mul(overhead)
            .ok_or_else(|| Error::Encode("session size overflow".to_string()))?;
        stored.checked_sub(overheads).ok_or_else(|| {
            Error::Encode("session chunk is shorter than encryption overhead".to_string())
        })
    }

    /// Prepare a detached verifier for a resumable upload session so chunk
    /// reading, BLAKE3 verification, and AEAD decryption run outside `&mut Engine`.
    ///
    /// Durability contract: nothing is committed here. Active `session_chunks`
    /// rows keep the staged chunks protected from GC; [`Engine::finish_commit_upload_session`]
    /// re-checks that the session chunks did not change and are still resident
    /// before appending the commit record.
    pub fn begin_commit_upload_session(&mut self, session_id: &str) -> Result<SessionCommitter> {
        self.ensure_index_current()?;
        let session = self
            .index
            .session(session_id)?
            .ok_or_else(|| Error::SessionNotFound {
                session_id: session_id.to_string(),
            })?;
        let chunks = self.index.session_chunks(session_id)?;
        let session_scheme = self
            .index
            .session_crypto_scheme(session_id)?
            .ok_or_else(|| Error::SessionNotFound {
                session_id: session_id.to_string(),
            })?;
        let current_scheme = u8::from(self.crypto.is_some());
        if session_scheme != current_scheme {
            if session_scheme == 1 && self.crypto.is_none() {
                return Err(Error::KeyRequired);
            }
            return Err(Error::Crypto(format!(
                "upload session uses crypto scheme {session_scheme}, but this engine uses {current_scheme}"
            )));
        }
        if chunks.is_empty() {
            return Err(Error::InvalidSessionSequence {
                session_id: session_id.to_string(),
                detail: "no chunks staged".to_string(),
            });
        }
        for (i, (seq, _, _)) in chunks.iter().enumerate() {
            if *seq as usize != i {
                return Err(Error::InvalidSessionSequence {
                    session_id: session_id.to_string(),
                    detail: format!("expected chunk seq {i}, found {seq}"),
                });
            }
        }
        let mut resolved = Vec::with_capacity(chunks.len());
        for (_, hash, len) in &chunks {
            let pack_entry = self.index.pack_entry(hash)?;
            resolved.push(ResolvedChunk {
                hash: *hash,
                len: *len,
                pack_entry,
            });
        }
        Ok(SessionCommitter {
            session_id: session_id.to_string(),
            name: session.name,
            crypto_scheme: session_scheme,
            chunks,
            resolved,
            reader: self.blob_reader(),
        })
    }

    /// Commit a pre-verified resumable upload session under `&mut Engine`.
    pub fn finish_commit_upload_session(
        &mut self,
        prepared: PreparedSessionCommit,
        user_meta: Vec<(String, String)>,
    ) -> Result<Committed> {
        self.ensure_index_current()?;
        if user_meta.iter().any(|(key, _)| key == IDEMPOTENCY_META_KEY) {
            return Err(Error::ReservedMetaKey {
                key: IDEMPOTENCY_META_KEY.to_string(),
            });
        }
        let session =
            self.index
                .session(&prepared.session_id)?
                .ok_or_else(|| Error::SessionNotFound {
                    session_id: prepared.session_id.clone(),
                })?;
        let current_scheme = u8::from(self.crypto.is_some());
        if prepared.crypto_scheme != current_scheme {
            if prepared.crypto_scheme == 1 && self.crypto.is_none() {
                return Err(Error::KeyRequired);
            }
            return Err(Error::Crypto(format!(
                "upload session uses crypto scheme {}, but this engine uses {current_scheme}",
                prepared.crypto_scheme
            )));
        }
        let live_chunks = self.index.session_chunks(&prepared.session_id)?;
        if live_chunks != prepared.expected_chunks {
            return Err(Error::InvalidSessionSequence {
                session_id: prepared.session_id.clone(),
                detail: "session chunks changed while preparing commit".to_string(),
            });
        }
        let body = Body::Chunked(prepared.body_chunks);
        self.ensure_staged_resident(&body)?;

        let now = now_unix_ms();
        let (object_id, version) = self.next_identity(&session.name)?;
        let record = Record::ObjectCommit(ObjectCommit {
            object_id,
            name: session.name.clone(),
            version,
            size: prepared.total_size,
            content_hash: prepared.content_hash,
            body,
            user_meta,
            created_at_unix_ms: now,
            crypto_scheme: prepared.crypto_scheme,
        });

        // ------------------------- COMMIT POINT -------------------------
        let lsn = match self.commit_record(&record, Some("engine.after_commit_point")) {
            Ok(lsn) => lsn,
            Err(error @ Error::IndexBehind { .. }) => {
                self.discard_session(&prepared.session_id);
                return Err(error);
            }
            Err(error) => return Err(error),
        };

        crate::failpoint!("engine.before_session_cleanup");
        self.discard_session(&prepared.session_id);

        Ok(Committed {
            object_id,
            name: session.name,
            version,
            size: prepared.total_size,
            content_hash: prepared.content_hash,
            lsn,
            deduplicated: false,
        })
    }

    /// Commit a staged upload session into an object version.
    pub fn commit_upload_session(
        &mut self,
        session_id: &str,
        user_meta: Vec<(String, String)>,
    ) -> Result<Committed> {
        let committer = self.begin_commit_upload_session(session_id)?;
        let prepared = committer.prepare()?;
        self.finish_commit_upload_session(prepared, user_meta)
    }

    /// Abort an upload session and discard its staging data.
    pub fn abort_upload_session(&mut self, session_id: &str) -> Result<bool> {
        let _ = self.blobs.drop_session_staging(session_id);
        self.index.drop_session(session_id)
    }

    // ---- maintenance ----

    /// Reclaim chunks whose grace period has expired.
    ///
    /// The index claim is held across the unlinks, so no commit can take a
    /// reference on a chunk being collected. If this fails partway the claim
    /// rolls back and the chunks stay collectable.
    pub fn collect_garbage(&mut self, now_ms: u64) -> Result<GcStats> {
        self.garbage_pass(now_ms, true)
    }

    /// Report what [`Self::collect_garbage`] would reclaim at `now_ms`,
    /// changing nothing.
    ///
    /// It runs the same selection inside the same claim transaction and then
    /// rolls the claim back instead of unlinking, so the report is exactly
    /// what a collection started at this moment would do. Writes that land
    /// before a later collection can still change the outcome. Operator
    /// surfaces (API, CLI, TUI) preview by default.
    pub fn preview_garbage(&mut self, now_ms: u64) -> Result<GcStats> {
        self.garbage_pass(now_ms, false)
    }

    /// Journal files a salvage or repair set aside that may hold acknowledged
    /// history. Garbage collection refuses to run while any exist.
    pub fn journal_set_aside(&self) -> Result<Vec<PathBuf>> {
        crate::journal::list_orphans(&self.layout.journal())
    }

    fn garbage_pass(&mut self, now_ms: u64, apply: bool) -> Result<GcStats> {
        self.ensure_maintenance_allowed("garbage collection")?;
        let set_aside = self.journal_set_aside()?;
        if !set_aside.is_empty() {
            return Err(Error::JournalSetAside {
                dir: self.layout.journal(),
                files: set_aside,
            });
        }
        self.ensure_index_current()?;
        let grace_ms = self.config.gc_grace.as_millis().min(u128::from(u64::MAX)) as u64;
        let cutoff = now_ms.saturating_sub(grace_ms);
        // Disk candidates stay transient: index.db must not acquire reference
        // rows or timestamps that the journal cannot reconstruct. File age is
        // only an orphan eligibility gate, never authority for a logical object.
        // Filter by mtime BEFORE querying SQLite so blobs younger than the grace
        // cutoff skip the index completely (and reuse the mtime from `walk()`).
        let index = &self.index;
        let mut orphans = std::collections::HashSet::new();
        self.blobs.walk(|entry| {
            if let crate::blob::LooseEntry::Blob { hash, modified, .. } = entry {
                let expired = modified
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .is_some_and(|m| m.as_millis() <= u128::from(cutoff));
                if expired && index.chunk_state(&hash)?.is_none() {
                    orphans.insert(hash);
                }
            }
            Ok(())
        })?;
        for pack_id in index.list_pack_ids()? {
            let path = self.layout.packs().join(format!("{pack_id}.pack"));
            if !physical_blob_expired(&path, cutoff)? {
                continue;
            }
            for (hash, _, _) in index.pack_entries_for_pack(&pack_id)? {
                if index.chunk_state(&hash)?.is_none() {
                    orphans.insert(hash);
                }
            }
        }
        crate::failpoint!("gc.after_orphan_discovery");

        let mut collection = self.index.begin_collection_with_orphans(cutoff, &orphans)?;
        let mut stats = GcStats {
            dry_run: !apply,
            chunks_claimed: collection.hashes().len() as u64,
            ..GcStats::default()
        };

        // Track parent directories of unlinked loose blobs so we sync each
        // touched fan-out directory once *after* releasing `pins.lock()` rather
        // than issuing an fsync(dir) per blob while holding the pin mutex.
        let mut dirty_dirs = std::collections::HashSet::new();
        for hash in collection.hashes().to_vec() {
            // Hold the pin table across the decision and the unlink: an upload
            // pins before it checks residency, so it either sees the chunk gone
            // and stores it again, or pinned it first and this pass leaves it.
            let pinned = self.pins.lock();
            if pinned.contains_key(&hash) {
                stats.chunks_pinned += 1;
                continue;
            }
            if collection.is_packed(&hash)? {
                if apply {
                    collection.remove_pack_entry(&hash)?;
                }
                stats.packed_blobs_removed += 1;
            } else if !apply {
                if self.blobs.contains(&hash) {
                    stats.blobs_removed += 1;
                } else {
                    stats.blobs_absent += 1;
                }
            } else {
                crate::failpoint!("gc.before_unlink");
                match self.blobs.remove_unsynced(&hash) {
                    Ok(Some(parent)) => {
                        dirty_dirs.insert(parent);
                        stats.blobs_removed += 1;
                    }
                    Ok(None) => stats.blobs_absent += 1,
                    Err(e) => {
                        drop(pinned);
                        collection.abort()?;
                        return Err(e);
                    }
                }
                crate::failpoint!("gc.after_unlink");
            }
        }

        if !apply {
            // Nothing was unlinked or removed: release the claim unchanged.
            collection.abort()?;
            return Ok(stats);
        }
        for dir in dirty_dirs {
            if let Err(e) = self.blobs.sync_dir(&dir) {
                collection.abort()?;
                return Err(e);
            }
        }
        collection.commit()?;

        if stats.packed_blobs_removed > 0 {
            self.compact_packs()?;
        }

        Ok(stats)
    }

    /// Compaction for packfiles: rewrites fragmented packs containing dead blobs,
    /// permanently reclaiming disk space and removing unlinked packed data.
    pub fn compact_packs(&mut self) -> Result<usize> {
        // Rewrite a partially dead pack when it is small (< 16 MiB), or for
        // large packs once at least 25% or 4 MiB is dead (100%-dead packs are
        // always removed immediately). Avoids rewriting a 64 MiB pack because
        // a single 5 KiB blob was deleted while keeping small packs compact.
        const LARGE_PACK_HYSTERESIS_THRESHOLD: u64 = 16 * 1024 * 1024;
        const MIN_DEAD_BYTES_TO_REWRITE: u64 = 4 * 1024 * 1024;

        self.ensure_maintenance_allowed("pack compaction")?;
        let packs_dir = self.layout.packs();
        let pack_files = crate::pack::list_pack_files(&packs_dir)?;
        if pack_files.is_empty() {
            return Ok(0);
        }

        let mut empty_packs = Vec::new();
        let mut fragmented_packs = Vec::new();

        // Dead space is decided from sizes alone: the index lists every live
        // entry of a pack, so a file larger than its live entries holds dead
        // or damaged bytes. No pack is read unless it is being rewritten.
        for (pack_id, pack_path) in pack_files {
            let live_entries = self.index.pack_entries_for_pack(&pack_id)?;
            if live_entries.is_empty() {
                empty_packs.push(pack_path);
                continue;
            }
            let file_len = std::fs::metadata(&pack_path)
                .map_err(|e| Error::io(&pack_path, e))?
                .len();
            let live_bytes: u64 = live_entries
                .iter()
                .map(|(_, _, len)| crate::pack::entry_size(*len))
                .sum();
            let dead_bytes = file_len.saturating_sub(live_bytes);
            if dead_bytes > 0
                && (file_len < LARGE_PACK_HYSTERESIS_THRESHOLD
                    || dead_bytes >= MIN_DEAD_BYTES_TO_REWRITE
                    || dead_bytes * 4 >= file_len)
            {
                fragmented_packs.push((pack_id, pack_path, live_entries));
            }
        }

        if empty_packs.is_empty() && fragmented_packs.is_empty() {
            return Ok(0);
        }

        let mut packs_compacted = 0;
        // A pack with no live entries lost them to collections whose index
        // transactions a power loss could still undo. Make them durable before
        // removing any pack, or the index could come back pointing into one.
        if !empty_packs.is_empty() {
            self.index.sync_durable()?;
            for pack_path in empty_packs {
                crate::failpoint!("pack.compact.before_pack_remove");
                match std::fs::remove_file(&pack_path) {
                    Ok(()) => packs_compacted += 1,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(Error::io(&pack_path, e)),
                }
            }
            self.durability
                .sync_dir(&packs_dir)
                .map_err(|e| Error::io(&packs_dir, e))?;
        }

        let mut all_new_entries = Vec::new();
        let mut old_packs_to_remove = Vec::new();

        for (_pack_id, pack_path, live_entries) in fragmented_packs {
            let source_file = match File::open(&pack_path) {
                Ok(f) => f,
                Err(_) => continue,
            };
            let new_pack_id = format!("pack_{}", new_session_id()?);
            let mut writer = crate::pack::PackWriter::create(&packs_dir, &new_pack_id)?;

            let mut unreadable = false;
            for (hash, offset, len) in &live_entries {
                match crate::pack::read_pack_blob_from_file(
                    &source_file,
                    &pack_path,
                    *offset,
                    *len,
                    hash,
                ) {
                    Ok(bytes) => {
                        writer.append(hash, &bytes)?;
                    }
                    Err(_) => {
                        unreadable = true;
                        break;
                    }
                }
            }
            if unreadable {
                // A live entry fails verification. Leave this pack exactly
                // as it is for scrub to report and repair to fix; the
                // unfinished replacement was never indexed.
                let new_path = writer.path().to_path_buf();
                drop(writer);
                self.durability
                    .remove_file(&new_path)
                    .map_err(|e| Error::io(&new_path, e))?;
                continue;
            }

            let new_index_entries = writer.finish_with(&self.durability)?;
            all_new_entries.extend(new_index_entries);
            old_packs_to_remove.push(pack_path);
        }

        if !old_packs_to_remove.is_empty() {
            self.durability
                .sync_dir(&packs_dir)
                .map_err(|e| Error::io(&packs_dir, e))?;
            crate::failpoint!("pack.compact.after_write");
            self.index.insert_pack_entries(&all_new_entries)?;
            crate::failpoint!("pack.compact.after_index_insert");
            // Old packs are only safe to remove once no index rolled back by a
            // power loss can still point into them.
            self.index.sync_durable()?;

            for old_pack_path in old_packs_to_remove {
                crate::failpoint!("pack.compact.before_old_remove");
                match std::fs::remove_file(&old_pack_path) {
                    Ok(()) => packs_compacted += 1,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(Error::io(&old_pack_path, e)),
                }
            }
            self.durability
                .sync_dir(&packs_dir)
                .map_err(|e| Error::io(&packs_dir, e))?;
        }

        Ok(packs_compacted)
    }

    /// Verify every payload against its own name, at full speed, holding the
    /// engine throughout. A running node uses [`Engine::scrubber`] instead.
    ///
    /// A single node can detect damage but cannot repair it. The report names
    /// what is broken so an operator, or eventually a peer, can act on it.
    pub fn scrub(&self) -> Result<ScrubReport> {
        let conn = self.index.connection();
        let scrubber = self.scrubber();
        scrubber.confirm(conn, scrubber.survey(conn, &mut Pace::unlimited())?)
    }

    /// Prepare a scrub that runs without the engine; see [`Scrubber::run`].
    pub fn scrubber(&self) -> Scrubber<D> {
        Scrubber::new(self.blobs.clone(), &self.layout, self.crypto.clone())
    }

    /// Drop staging that no live session claims, and sessions past their TTL.
    ///
    /// Nothing here was ever acknowledged, so nothing here can be lost.
    pub fn sweep_staging(&mut self, now_ms: u64) -> Result<(u64, u64)> {
        let ttl_ms = self
            .config
            .session_ttl
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let cutoff = now_ms.saturating_sub(ttl_ms);

        let mut sessions_swept = 0u64;
        for session in self.index.sessions_idle_since(cutoff)? {
            self.blobs.drop_session_staging(&session.session_id)?;
            self.index.drop_session(&session.session_id)?;
            sessions_swept += 1;
        }

        let live: Vec<String> = self
            .index
            .sessions()?
            .into_iter()
            .map(|s| s.session_id)
            .collect();

        let mut staging_swept = 0u64;
        for dir in self.blobs.staging_sessions()? {
            if !live.contains(&dir) {
                self.blobs.drop_session_staging(&dir)?;
                staging_swept += 1;
            }
        }

        Ok((sessions_swept, staging_swept))
    }

    /// Copy live records forward from old segments and delete compacted segments.
    /// Compact old journal segments by copying forward live records.
    pub fn compact(&mut self, older_than_ms: u64) -> Result<CompactionStats> {
        self.compact_with_retention(older_than_ms, None)
    }

    /// Compact old journal segments with an explicit replication retention floor.
    ///
    /// Segments containing LSNs >= `retention_floor_lsn` are preserved for active replicas.
    ///
    /// Durability contract: compaction decides which records are live by
    /// consulting the index, then removes the original segments. It therefore
    /// refuses to run unless the index has materialized every durable journal
    /// record. A commit whose index apply failed after the journal fsync is
    /// still committed; judging liveness from that stale index would drop the
    /// only copy of it. Reopening the engine replays the journal and clears
    /// the condition.
    ///
    /// Copy-forward changes journal order: copies land after records in
    /// segments that were not compacted. The index therefore never derives
    /// "newest" from LSN (heads and version numbers follow version order), and
    /// each copied object version carries its complete current state rather
    /// than the records that produced it, so the live index and a rebuild from
    /// the compacted journal agree.
    pub fn compact_with_retention(
        &mut self,
        older_than_ms: u64,
        retention_floor_lsn: Option<u64>,
    ) -> Result<CompactionStats> {
        self.compact_with_policy(RetentionPolicy {
            older_than_ms,
            floor_lsn: retention_floor_lsn,
            ..RetentionPolicy::default()
        })
    }

    /// [`Engine::compact_with_retention`] with every retention bound explicit.
    /// A segment is compacted only when all of them allow it, so the history
    /// kept is the largest any one of them asks for.
    pub fn compact_with_policy(&mut self, policy: RetentionPolicy) -> Result<CompactionStats> {
        let RetentionPolicy {
            older_than_ms,
            floor_lsn: retention_floor_lsn,
            retain_newest_bytes,
            min_dead_percent,
            max_segments,
        } = policy;
        self.ensure_maintenance_allowed("journal compaction")?;
        // Every record in a segment this pass may drop is at or below the
        // checkpoint, so no index rolled back by a power loss can need one.
        self.checkpoint()?;
        let all_segments = crate::journal::replay::list_segments(&self.layout.journal())?;
        let now = now_unix_ms();
        let cutoff = now.saturating_sub(older_than_ms);
        let current_active_path = self.journal.current_segment_path().to_path_buf();

        // The end of the longest run of segments with enough to reclaim. The
        // segments are not read for this: a pass that finds nothing to do must
        // not cost anything.
        let mut worthwhile = all_segments.len();
        if min_dead_percent > 0 {
            worthwhile = 0;
            let first_lsn = all_segments.first().map_or(0, |segment| segment.first_lsn);
            for (index, next) in all_segments.iter().enumerate().skip(1) {
                let records = next.first_lsn.saturating_sub(first_lsn);
                let live = self.index.live_records_before(next.first_lsn)?;
                let dead = records.saturating_sub(live);
                if u128::from(dead) * 100 >= u128::from(records) * u128::from(min_dead_percent) {
                    worthwhile = index;
                }
            }
        }

        // Bytes of journal newer than each segment, for the size bound.
        let mut sizes = Vec::with_capacity(all_segments.len());
        for segment in &all_segments {
            sizes.push(
                std::fs::metadata(&segment.path)
                    .map_err(|e| Error::io(&segment.path, e))?
                    .len(),
            );
        }
        let mut newer_bytes = vec![0u64; sizes.len()];
        for index in (0..sizes.len().saturating_sub(1)).rev() {
            newer_bytes[index] = newer_bytes[index + 1].saturating_add(sizes[index + 1]);
        }

        let mut stats = CompactionStats {
            segments_examined: all_segments.len(),
            ..Default::default()
        };
        let trash_floor = now.saturating_sub(TRASH_RETENTION.as_millis() as u64);
        // Object versions whose current state was already re-appended during
        // this pass. One copy carries the complete state, so duplicates left
        // behind by an interrupted earlier pass are not multiplied.
        let mut copied_versions = std::collections::HashSet::new();
        let mut copied_configs = std::collections::HashSet::new();
        let mut copied_quotas = std::collections::HashSet::new();

        // Only an unbroken run of the oldest segments is ever compacted. The
        // copy rules below drop delete, restore, and purge records on the
        // basis that every commit they refer to sits in the same run or an
        // earlier one, which only holds for a prefix of the journal. Every
        // `break` below therefore ends the pass rather than skipping ahead.
        for (segment_index, segment_info) in all_segments.iter().enumerate() {
            if segment_info.path == current_active_path || segment_index >= worthwhile {
                break;
            }
            if max_segments > 0 && stats.segments_compacted >= max_segments {
                return Ok(stats);
            }
            // Too little history would remain after this segment.
            if newer_bytes[segment_index] < retain_newest_bytes {
                break;
            }
            // If the next segment starts above the follower retention floor,
            // this segment holds LSNs at or above the floor — stop before
            // reading and decoding 64 MiB unnecessarily.
            if let Some(floor) = retention_floor_lsn {
                if all_segments
                    .get(segment_index + 1)
                    .is_some_and(|next| next.first_lsn > floor)
                {
                    break;
                }
            }

            let file_len = sizes[segment_index];
            let mut header_buf = [0u8; crate::journal::SEGMENT_HEADER_LEN];
            let mut file =
                File::open(&segment_info.path).map_err(|e| Error::io(&segment_info.path, e))?;
            file.read_exact(&mut header_buf)
                .map_err(|e| Error::io(&segment_info.path, e))?;
            let header = crate::journal::SegmentHeader::decode(&header_buf, &segment_info.path)?;

            // Not monotonic if the clock stepped backwards, so a newer segment
            // may look old enough; stopping here keeps the prefix property.
            if header.created_at_unix_ms > cutoff {
                break;
            }

            let mut reader = std::io::BufReader::with_capacity(256 * 1024, file);
            let mut offset = crate::journal::SEGMENT_HEADER_LEN as u64;
            let mut current_lsn = header.first_lsn;
            let mut scratch = Vec::new();
            let mut records_to_copy = Vec::new();

            loop {
                let outcome = crate::journal::frame::read_frame(&mut reader, &mut scratch)
                    .map_err(|e| Error::io(&segment_info.path, e))?;
                match outcome {
                    crate::journal::FrameOutcome::Record { kind, flags } => {
                        offset += crate::journal::frame::frame_len(scratch.len()) as u64;
                        // An optional kind this version does not understand
                        // cannot be judged live or dead, so it travels
                        // verbatim; whatever wrote it may need it later.
                        let Some(record) = Record::decode(kind, &scratch, current_lsn)? else {
                            records_to_copy.push(CompactionCopy::Raw {
                                kind,
                                flags,
                                payload: scratch.clone(),
                            });
                            current_lsn += 1;
                            continue;
                        };
                        match &record {
                            Record::ObjectCommit(commit) => {
                                // Re-append the version's current state, not
                                // its history: the commit, then an explicit
                                // per-version delete if it is in Trash. Replay
                                // of the tail then reaches the same state
                                // whatever the uncompacted segments before it
                                // say, because their deletes and restores of
                                // this version find nothing to act on during a
                                // rebuild and are no-ops on the live index.
                                let key = (commit.object_id, commit.version);
                                let current = if copied_versions.contains(&key) {
                                    None
                                } else {
                                    self.index.version(&commit.object_id, commit.version)?
                                };
                                if let Some(version) = current {
                                    let retained = version
                                        .deleted_at_unix_ms
                                        .is_none_or(|deleted| deleted > trash_floor);
                                    if retained {
                                        let tombstone =
                                            version.deleted_at_unix_ms.map(|deleted_at_unix_ms| {
                                                Record::ObjectDelete(ObjectDelete {
                                                    object_id: commit.object_id,
                                                    name: version.name.clone(),
                                                    version: Some(commit.version),
                                                    deleted_at_unix_ms,
                                                })
                                            });
                                        copied_versions.insert(key);
                                        records_to_copy.push(CompactionCopy::Record(record));
                                        records_to_copy
                                            .extend(tombstone.map(CompactionCopy::Record));
                                    }
                                }
                            }
                            // Never copied verbatim. Their effect on every
                            // version still in the index travels with that
                            // version's commit copy, and the prefix rule means
                            // that commit is in this run or an earlier one.
                            // Copying a whole-object delete to the tail would
                            // also tombstone versions committed after it.
                            Record::ObjectDelete(_)
                            | Record::ObjectRestore(_)
                            | Record::ObjectPurge(_) => {}
                            Record::ConfigSet(cfg) => {
                                if !copied_configs.contains(&cfg.key) {
                                    if let Some(val) = self.index.config(&cfg.key)? {
                                        if val == cfg.value {
                                            copied_configs.insert(cfg.key.clone());
                                            records_to_copy.push(CompactionCopy::Record(record));
                                        }
                                    }
                                }
                            }
                            Record::QuotaUsage(usage)
                                if !copied_quotas.contains(&usage.scope_id)
                                    && self.index.quota_usage(&usage.scope_id)? == usage.bytes =>
                            {
                                copied_quotas.insert(usage.scope_id.clone());
                                records_to_copy.push(CompactionCopy::Record(record));
                            }
                            Record::SecurityEvent(_) => {
                                // Audit history is authoritative too. Never
                                // discard a security event merely because it
                                // has already been materialized in SQLite.
                                records_to_copy.push(CompactionCopy::Record(record));
                            }
                            _ => {}
                        }
                        current_lsn += 1;
                    }
                    crate::journal::FrameOutcome::Incomplete => {
                        if offset < file_len {
                            return Err(Error::Decode {
                                lsn: current_lsn,
                                reason: "incomplete frame in a closed segment".to_string(),
                            });
                        }
                        break;
                    }
                    crate::journal::FrameOutcome::Corrupt(reason) => {
                        return Err(Error::Decode {
                            lsn: current_lsn,
                            reason: format!("corrupt frame during compaction: {reason}"),
                        });
                    }
                }
            }

            // If a follower is replicating from an LSN within or below this
            // segment, retain it and everything after it.
            if let Some(floor) = retention_floor_lsn {
                if current_lsn >= floor {
                    break;
                }
            }

            // Copy-forward live records. The copied journal records must be
            // durable before the derived index cursor can advance.
            let mut copied = Vec::with_capacity(records_to_copy.len());
            for item in records_to_copy {
                match item {
                    CompactionCopy::Record(record) => {
                        let new_lsn = self.journal.append_record(&record)?;
                        copied.push((new_lsn, Some(record)));
                    }
                    CompactionCopy::Raw {
                        kind,
                        flags,
                        payload,
                    } => {
                        let new_lsn = self.journal.append(kind, flags, &payload)?;
                        copied.push((new_lsn, None));
                    }
                }
            }
            self.journal.sync()?;

            crate::failpoint!("compact.after_journal_sync");

            if !copied.is_empty() {
                self.index.apply_entries(&copied)?;
                crate::failpoint!("compact.after_index_apply");
                stats.records_copied += copied.len() as u64;
            }

            crate::failpoint!("compact.before_segment_remove");
            self.durability
                .remove_file(&segment_info.path)
                .map_err(|e| Error::io(&segment_info.path, e))?;
            stats.segments_compacted += 1;
            stats.bytes_reclaimed += file_len;
        }

        self.compact_packs()?;

        Ok(stats)
    }

    /// Force active segment to roll to a new segment.
    pub fn roll_journal(&mut self) -> Result<()> {
        self.journal.force_roll()
    }

    /// Reuse the object identity a name already has, so version history stays
    /// coherent even across a delete.
    fn next_identity(&self, name: &str) -> Result<(ObjectId, u64)> {
        if let Some(head) = self.index.head(name)? {
            return Ok((head.object_id, head.version + 1));
        }
        if let Some(previous) = self.index.latest_version_of(name)? {
            return Ok((previous.object_id, previous.version + 1));
        }
        Ok((ObjectId(random_bytes::<16>()?), 1))
    }

    /// Refuse to write when the volume is nearly full.
    ///
    /// Running a filesystem to zero is a classic corruption trigger, and SQLite
    /// needs headroom to commit at all.
    fn ensure_free_space(&self) -> Result<()> {
        self.space_floor().check()
    }

    /// Best-effort cleanup of a finished or abandoned session.
    ///
    /// Failures are deliberately swallowed: the session row and its staging are
    /// both garbage by this point, and the boot sweep is the backstop. Turning a
    /// cleanup failure into a request failure would be a lie about durability.
    fn discard_session(&mut self, session_id: &str) {
        let _ = self.blobs.drop_session_staging(session_id);
        let _ = self.index.drop_session(session_id);
    }
}

/// Records that drop overwritten versions for good.
///
/// A purge only acts on a deleted version, so each one is deleted first, as of
/// the moment it was replaced. That starts its chunks' grace period when they
/// stopped being current, the way deleting a file does. Dying between the two
/// records leaves a deleted version that expires like any other in Trash.
fn purge_old_version_records(old: Vec<OldVersion>, now_ms: u64) -> Vec<Record> {
    old.into_iter()
        .flat_map(|old| {
            let OldVersion {
                version,
                superseded_at_unix_ms,
            } = old;
            [
                Record::ObjectDelete(ObjectDelete {
                    object_id: version.object_id,
                    name: version.name.clone(),
                    version: Some(version.version),
                    deleted_at_unix_ms: superseded_at_unix_ms,
                }),
                Record::ObjectPurge(ObjectPurge {
                    object_id: version.object_id,
                    name: version.name,
                    version: version.version,
                    purged_at_unix_ms: now_ms,
                }),
            ]
        })
        .collect()
}

/// A chunk's planned location no longer exists (as opposed to existing and
/// failing verification).
fn is_absent(error: &Error) -> bool {
    match error {
        Error::BlobMissing { .. } => true,
        Error::Io { source, .. } => source.kind() == std::io::ErrorKind::NotFound,
        _ => false,
    }
}

/// A record compaction carries forward: decoded, or an optional kind this
/// version does not understand and copies byte for byte.
enum CompactionCopy {
    Record(Record),
    Raw {
        kind: u8,
        flags: u8,
        payload: Vec<u8>,
    },
}

fn physical_blob_expired(path: &Path, cutoff_ms: u64) -> Result<bool> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(Error::io(path, error)),
    };
    // An unavailable or unrepresentable timestamp cannot prove that a payload
    // has aged through the grace window. Keep it conservatively.
    Ok(metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|modified| modified.as_millis() <= u128::from(cutoff_ms)))
}

fn scoped_idempotency_key(name: &str, token: &str) -> String {
    let mut hasher = crate::hash::Blake3Hasher::new();
    hasher.update(b"localgarage:idempotency:v1\0");
    hasher.update(&(name.len() as u64).to_le_bytes());
    hasher.update(name.as_bytes());
    hasher.update(token.as_bytes());
    format!("scoped:{}", hasher.finish().to_hex())
}

fn crypto_overhead(scheme: u8) -> Result<u64> {
    match scheme {
        0 => Ok(0),
        1 => Ok(crate::crypto::CRYPTO_OVERHEAD as u64),
        _ => Err(Error::Encode(format!(
            "unknown session crypto scheme {scheme}"
        ))),
    }
}

/// Exclusive claim on the data directory, held for the life of the engine.
struct DataDirLock<D: Durability> {
    file: File,
    durability: D,
}

impl<D: Durability> DataDirLock<D> {
    fn acquire(path: &Path, durability: D) -> Result<Self> {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .map_err(|e| Error::io(path, e))?;

        let acquired = durability
            .try_lock_file(&file)
            .map_err(|e| Error::io(path, e))?;

        if !acquired {
            return Err(Error::DataDirLocked {
                path: path.to_path_buf(),
            });
        }

        use std::io::{Seek, SeekFrom, Write};
        let _ = file.seek(SeekFrom::Start(0));
        let _ = file.set_len(0);
        let _ = writeln!(file, "{}", std::process::id());
        let _ = file.flush();

        Ok(DataDirLock { file, durability })
    }
}

impl<D: Durability> Drop for DataDirLock<D> {
    fn drop(&mut self) {
        let _ = self.file.set_len(0);
        let _ = self.durability.unlock_file(&self.file);
    }
}

/// Detached verifier for a resumable upload session.
///
/// Obtained from [`Engine::begin_commit_upload_session`] and executed outside
/// `&mut Engine` so verifying and decrypting multi-gigabyte uploads does not
/// block concurrent writes.
#[derive(Debug)]
pub struct SessionCommitter {
    session_id: String,
    name: String,
    crypto_scheme: u8,
    chunks: Vec<(u32, Blake3, u32)>,
    resolved: Vec<ResolvedChunk>,
    reader: BlobReader,
}

impl SessionCommitter {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Read, BLAKE3-verify, and optionally AEAD-decrypt every chunk of the
    /// session outside `&mut Engine`, computing the manifest content hash and
    /// logical plaintext size.
    pub fn prepare(self) -> Result<PreparedSessionCommit> {
        let mut content_hasher = crate::hash::Blake3Hasher::new();
        let mut body_chunks = Vec::with_capacity(self.resolved.len());
        let mut total_size = 0u64;

        for chunk in &self.resolved {
            let chunk_bytes = self.reader.fetch_chunk(chunk)?;
            if chunk_bytes.len() as u64 != u64::from(chunk.len) {
                return Err(Error::ChunkLenMismatch {
                    hash: chunk.hash.to_hex(),
                    expected: u64::from(chunk.len),
                    actual: chunk_bytes.len() as u64,
                });
            }
            let plain_bytes = if self.crypto_scheme == 1 {
                let crypto = self.reader.crypto.as_ref().ok_or(Error::KeyRequired)?;
                crypto.decrypt_chunk_in_place(chunk_bytes)?
            } else {
                chunk_bytes
            };
            let expected_len = if self.crypto_scheme == 1 {
                plain_bytes.len() as u64 + crate::crypto::CRYPTO_OVERHEAD as u64
            } else {
                plain_bytes.len() as u64
            };
            if expected_len != u64::from(chunk.len) {
                return Err(Error::ChunkLenMismatch {
                    hash: chunk.hash.to_hex(),
                    expected: u64::from(chunk.len),
                    actual: expected_len,
                });
            }
            content_hasher.update(&plain_bytes);
            total_size += plain_bytes.len() as u64;
            body_chunks.push(crate::journal::ChunkRef {
                hash: chunk.hash,
                len: chunk.len,
            });
        }

        Ok(PreparedSessionCommit {
            session_id: self.session_id,
            name: self.name,
            crypto_scheme: self.crypto_scheme,
            expected_chunks: self.chunks,
            body_chunks,
            total_size,
            content_hash: content_hasher.finish(),
        })
    }
}

/// Verified resumable upload ready for [`Engine::finish_commit_upload_session`].
#[derive(Debug)]
pub struct PreparedSessionCommit {
    session_id: String,
    name: String,
    crypto_scheme: u8,
    expected_chunks: Vec<(u32, Blake3, u32)>,
    body_chunks: Vec<crate::journal::ChunkRef>,
    total_size: u64,
    content_hash: Blake3,
}

impl PreparedSessionCommit {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn size(&self) -> u64 {
        self.total_size
    }
}

pub(crate) fn read_node_id(path: &Path) -> Result<NodeId> {
    let text = std::fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
    let mut bytes = [0u8; 16];
    let trimmed = text.trim();
    if trimmed.len() != 32 {
        return Err(Error::BadNodeFile {
            path: path.to_path_buf(),
        });
    }
    for (i, byte) in bytes.iter_mut().enumerate() {
        let pair = trimmed
            .get(i * 2..i * 2 + 2)
            .ok_or_else(|| Error::BadNodeFile {
                path: path.to_path_buf(),
            })?;
        *byte = u8::from_str_radix(pair, 16).map_err(|_| Error::BadNodeFile {
            path: path.to_path_buf(),
        })?;
    }
    Ok(NodeId::from_bytes(bytes))
}

/// Whether the index cursor is older than the first record the journal still
/// holds. A fresh index has no cursor and starts wherever the journal does.
fn index_predates_journal(index: &Index, journal_dir: &Path) -> Result<bool> {
    let Some(cursor) = index.last_applied_lsn()? else {
        return Ok(false);
    };
    let segments = crate::journal::replay::list_segments(journal_dir)?;
    Ok(segments
        .first()
        .is_some_and(|first| first.first_lsn > cursor.saturating_add(1)))
}

/// Require the journal to hold, undamaged, everything the index has applied.
/// Changes nothing on disk. An index that is absent, unreadable or another
/// node's says nothing, and passes.
fn check_journal_reaches_index(layout: &Layout) -> Result<()> {
    let node_id = read_node_id(&layout.node_file())?;
    let index_next = Index::peek_resume_from(&layout.index(), node_id).unwrap_or(0);
    let outcome =
        crate::journal::replay(&layout.journal(), node_id, Lsn::MAX, |_, _, _, _| Ok(()))?;
    if let Some(truncation) = &outcome.truncation {
        truncation.refuse_below(index_next)?;
    }
    if index_next > outcome.next_lsn {
        return Err(Error::IndexAhead {
            index_next,
            journal_next: outcome.next_lsn,
        });
    }
    Ok(())
}

/// Remove `index.db` and its WAL files. Only ever called under the data
/// directory lock, with no connection open.
fn remove_index_files(layout: &Layout) -> Result<()> {
    let index_path = layout.index();
    let wal_path = layout.root().join("index.db-wal");
    let shm_path = layout.root().join("index.db-shm");
    for path in [&index_path, &wal_path, &shm_path] {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            // Reusing a database we failed to remove would not be a rebuild.
            Err(e) => return Err(Error::io(path, e)),
        }
    }
    Ok(())
}

fn new_session_id() -> Result<String> {
    let bytes = random_bytes::<16>()?;
    let mut out = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).map_err(|e| Error::Entropy {
        detail: e.to_string(),
    })?;
    Ok(bytes)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{CryptoSuite, MasterKey};
    use crate::durability::PlatformDurability;
    use tempfile::tempdir;

    #[test]
    fn test_engine_encrypted_storage_round_trip() {
        let dir = tempdir().unwrap();
        init(dir.path()).unwrap();

        let key = MasterKey::from_passphrase("vault-pass-123", None).unwrap();
        let crypto = CryptoSuite::new(key.clone());

        let (mut engine, _) =
            Engine::open(dir.path(), PlatformDurability, EngineConfig::default()).unwrap();
        engine = engine.with_crypto(crypto);

        let data = b"Confidential financial statement data";
        let committed = engine.put("records/2026.txt", &data[..]).unwrap();

        assert_eq!(committed.size, data.len() as u64);

        // Read back with correct key
        let mut out = Vec::new();
        let size = engine.get("records/2026.txt", &mut out).unwrap().unwrap();
        assert_eq!(size, data.len() as u64);
        assert_eq!(&out[..], &data[..]);

        // Range read with correct key
        let mut range_out = Vec::new();
        let range_size = engine
            .get_range("records/2026.txt", 0, 11, &mut range_out)
            .unwrap()
            .unwrap();
        assert_eq!(range_size, 12);
        assert_eq!(&range_out[..], b"Confidential");

        // Open engine without crypto: reading an encrypted object must return Error::KeyRequired
        drop(engine);
        let (raw_engine, _) =
            Engine::open(dir.path(), PlatformDurability, EngineConfig::default()).unwrap();
        let mut raw_out = Vec::new();
        let res = raw_engine.get("records/2026.txt", &mut raw_out);
        assert!(
            matches!(res, Err(Error::KeyRequired)),
            "Unkeyed engine must return Error::KeyRequired for encrypted objects"
        );
    }

    #[test]
    fn test_engine_encrypted_deduplication() {
        let dir = tempdir().unwrap();
        init(dir.path()).unwrap();

        let key = MasterKey::from_passphrase("vault-pass-123", None).unwrap();
        let crypto = CryptoSuite::new(key);

        let (mut engine, _) =
            Engine::open(dir.path(), PlatformDurability, EngineConfig::default()).unwrap();
        engine = engine.with_crypto(crypto);

        // Larger than 4KB inline to test chunk deduplication
        let chunked_data = vec![77u8; 100_000];

        let c1 = engine.put("doc1.bin", &chunked_data[..]).unwrap();
        assert!(!c1.deduplicated);

        let c2 = engine.put("doc2.bin", &chunked_data[..]).unwrap();
        assert!(
            c2.deduplicated,
            "Identical encrypted files must be deduplicated"
        );
    }

    #[test]
    fn security_event_replays_and_rebuilds_with_state() {
        let dir = tempdir().unwrap();
        init(dir.path()).unwrap();
        let (mut engine, _) =
            Engine::open(dir.path(), PlatformDurability, EngineConfig::default()).unwrap();

        let event = crate::journal::SecurityEvent {
            event_id: "evt_test_security".to_string(),
            actor_account_id: Some("usr_admin".to_string()),
            target_account_id: Some("usr_member".to_string()),
            target_token_id: None,
            action: "account.disabled".to_string(),
            result: "success".to_string(),
            created_at_unix_ms: 1,
            correlation_id: "op_test_security".to_string(),
            detail: "account disabled".to_string(),
        };
        engine
            .set_config_with_security_event("test.security.state", "disabled", event.clone())
            .unwrap();
        assert_eq!(
            engine.config("test.security.state").unwrap(),
            Some("disabled".to_string())
        );
        assert_eq!(
            engine
                .reader()
                .index_reader()
                .unwrap()
                .security_events_after(None, 10)
                .unwrap()
                .len(),
            1
        );

        drop(engine);
        std::fs::remove_file(dir.path().join("index.db")).unwrap();
        let (rebuilt, _) =
            Engine::open(dir.path(), PlatformDurability, EngineConfig::default()).unwrap();
        assert_eq!(
            rebuilt.config("test.security.state").unwrap(),
            Some("disabled".to_string())
        );
        let events = rebuilt
            .reader()
            .index_reader()
            .unwrap()
            .security_events_after(None, 10)
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, event);
    }
}
