//! Verified, ciphertext-preserving directory backups.
//!
//! A backup contains only journal history and immutable payloads. The SQLite
//! index and staging sessions are intentionally excluded because both are
//! derived/transient and are recreated when the target is opened.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::durability::Durability;
use crate::engine::{Engine, MaintenanceHold};
use crate::hash::{Blake3, Blake3Hasher};
use crate::journal::record::{Body, ObjectId, Record};
use crate::journal::replay::{list_segments, replay_with, ReplayPolicy};
use crate::{Error, NodeId, Result};

pub const BACKUP_FORMAT_VERSION: u32 = 1;
pub const MANIFEST_FILE: &str = "manifest.bin";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupFile {
    pub path: String,
    pub bytes: u64,
    pub blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupManifest {
    pub format_version: u32,
    pub source_node_id: String,
    pub cutoff_lsn: u64,
    pub encrypted: bool,
    pub complete: bool,
    pub total_bytes: u64,
    pub files: Vec<BackupFile>,
}

/// Payloads a backup should hold but cannot, because the source lost them.
///
/// Every chunk is compared with the hash it is filed under, so a file the
/// disk has silently damaged is found here rather than after a restore.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PayloadDamage {
    /// Chunks some object needs whose bytes no longer match their hash.
    pub damaged: Vec<String>,
    /// Chunks some object needs that are not there at all.
    pub missing: Vec<String>,
    /// Names of the objects that need them, in any retained version.
    pub objects: Vec<String>,
}

impl PayloadDamage {
    pub fn is_empty(&self) -> bool {
        self.damaged.is_empty() && self.missing.is_empty()
    }

    fn refuse(&self) -> Result<()> {
        if self.is_empty() {
            return Ok(());
        }
        Err(Error::BackupDamaged {
            damage: Box::new(self.clone()),
        })
    }
}

impl std::fmt::Display for PayloadDamage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const SHOWN: usize = 5;
        write!(
            f,
            "{} damaged and {} missing chunk(s), affecting {} object(s): {}",
            self.damaged.len(),
            self.missing.len(),
            self.objects.len(),
            self.objects[..self.objects.len().min(SHOWN)].join(", ")
        )?;
        match self.objects.len().saturating_sub(SHOWN) {
            0 => Ok(()),
            more => write!(f, " and {more} more"),
        }
    }
}

/// What to do about objects whose payload the source has already lost.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OnDamage {
    /// Fail with [`Error::BackupDamaged`], naming the objects.
    #[default]
    Refuse,
    /// Go on without the lost payloads and report them. Everything else is
    /// verified as usual; the affected objects fail to read after a restore.
    Accept,
}

pub struct BackupSnapshot<D: Durability + Clone> {
    pub layout: crate::engine::Layout,
    pub source_node_id: String,
    pub cutoff_lsn: u64,
    pub encrypted: bool,
    pub journal_lengths: Vec<(String, u64)>,
    pub durability: D,
    node_id: NodeId,
    /// Keeps packing, collection, and compaction from moving or removing the
    /// files being copied. Released when the snapshot is dropped.
    _hold: MaintenanceHold,
}

/// Create and atomically publish a verified backup bundle.
///
/// Capture the durable journal cutoff and immutable source metadata. The
/// caller only needs to hold the engine lock for this short operation; the
/// actual copy can proceed while ordinary writes continue.
///
/// The snapshot holds off destructive maintenance until it is dropped, so
/// every file it lists stays where the copy expects it. Ordinary writes only
/// add files, and a later journal roll lands outside the captured segments.
pub fn capture<D, C>(engine: &mut Engine<D, C>) -> Result<BackupSnapshot<D>>
where
    D: Durability + Clone,
    C: crate::chunk::Chunker,
{
    let layout = engine.layout().clone();
    let cutoff_lsn = engine.backup_cutoff_lsn()?;
    let mut journal_lengths = Vec::new();
    for segment in list_segments(&layout.journal())? {
        let metadata = fs::metadata(&segment.path).map_err(|e| Error::io(&segment.path, e))?;
        let name = segment
            .path
            .file_name()
            .ok_or_else(|| Error::Encode("journal segment has no file name".to_string()))?
            .to_string_lossy()
            .to_string();
        journal_lengths.push((format!("journal/{name}"), metadata.len()));
    }
    let hold = engine.hold_maintenance();
    crate::failpoint!("backup.after_cutoff_capture");
    Ok(BackupSnapshot {
        layout,
        source_node_id: engine.node_id().to_string(),
        cutoff_lsn,
        encrypted: engine.is_encrypted(),
        journal_lengths,
        durability: engine.durability(),
        node_id: engine.node_id(),
        _hold: hold,
    })
}

/// Create and atomically publish a backup from a short-lived snapshot.
pub fn create<D, C>(
    engine: &mut Engine<D, C>,
    backup_root: &Path,
    name: &str,
) -> Result<(PathBuf, BackupManifest)>
where
    D: Durability + Clone,
    C: crate::chunk::Chunker,
{
    let snapshot = capture(engine)?;
    create_snapshot(snapshot, backup_root, name)
}

/// Create and atomically publish a backup from a snapshot, refusing if the
/// source has lost a payload any object needs.
pub fn create_snapshot<D>(
    snapshot: BackupSnapshot<D>,
    backup_root: &Path,
    name: &str,
) -> Result<(PathBuf, BackupManifest)>
where
    D: Durability + Clone,
{
    let (path, manifest, _) = create_snapshot_with(snapshot, backup_root, name, OnDamage::Refuse)?;
    Ok((path, manifest))
}

/// [`create_snapshot`] with a choice about payloads the source has lost.
///
/// Durability contract: the bundle appears under its final name only once
/// every file in it, its manifest, and their directories are on stable
/// storage. Nothing is published on an error, and the partial copy is removed.
pub fn create_snapshot_with<D>(
    snapshot: BackupSnapshot<D>,
    backup_root: &Path,
    name: &str,
    on_damage: OnDamage,
) -> Result<(PathBuf, BackupManifest, PayloadDamage)>
where
    D: Durability + Clone,
{
    validate_backup_name(name)?;
    fs::create_dir_all(backup_root).map_err(|e| Error::io(backup_root, e))?;

    let final_path = backup_root.join(name);
    if final_path.exists() {
        return Err(Error::Encode(format!(
            "backup already exists: {}",
            final_path.display()
        )));
    }
    let temp_name = format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let temp_path = backup_root.join(temp_name);
    fs::create_dir_all(&temp_path).map_err(|e| Error::io(&temp_path, e))?;
    crate::durability::keep_to_owner(&temp_path);
    let result = fill_and_publish(snapshot, backup_root, &temp_path, &final_path, on_damage);
    if result.is_err() {
        // A full-size copy that will never be published only eats the space
        // the next attempt needs.
        let _ = fs::remove_dir_all(&temp_path);
    }
    let (manifest, damage) = result?;
    Ok((final_path, manifest, damage))
}

fn fill_and_publish<D>(
    snapshot: BackupSnapshot<D>,
    backup_root: &Path,
    temp_path: &Path,
    final_path: &Path,
    on_damage: OnDamage,
) -> Result<(BackupManifest, PayloadDamage)>
where
    D: Durability + Clone,
{
    let durability = snapshot.durability.clone();
    let mut files = Vec::new();
    let mut copy_buf = vec![0u8; 1024 * 1024];
    let mut dirty_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut created_dirs: BTreeSet<PathBuf> = BTreeSet::new();

    let journal_limits: std::collections::HashMap<&str, u64> = snapshot
        .journal_lengths
        .iter()
        .map(|(path, bytes)| (path.as_str(), *bytes))
        .collect();
    for (source, relative) in authoritative_files(&snapshot.layout)? {
        // A writer may roll the active journal after the cutoff has been
        // captured. Those later segments are outside this snapshot and must
        // not be published with a manifest whose cutoff predates them.
        if relative.starts_with("journal/") && !journal_limits.contains_key(relative.as_str()) {
            continue;
        }
        let limit = journal_limits.get(relative.as_str()).copied();
        let destination = temp_path.join(&relative);
        let entry = copy_file_limited_buffered(
            &source,
            &destination,
            &durability,
            limit,
            &mut copy_buf,
            &mut created_dirs,
            &mut dirty_dirs,
        )?;
        if loose_blob_hash(&relative).is_some_and(|hash| hash.to_hex() != entry.1) {
            // Its bytes are useless to everyone, and in a restored vault they
            // would only stand where a fresh copy belongs. If an object needs
            // it, the payload check below says so.
            fs::remove_file(&destination).map_err(|e| Error::io(&destination, e))?;
            continue;
        }
        files.push(BackupFile {
            path: relative,
            bytes: entry.0,
            blake3: entry.1,
        });
    }
    for dir in &dirty_dirs {
        durability.sync_dir(dir).map_err(|e| Error::io(dir, e))?;
    }
    crate::failpoint!("backup.after_payload_copy");

    // Every captured segment must have been copied at its captured length,
    // and together they must replay cleanly to the cutoff. A segment that
    // vanished or shrank would otherwise publish a bundle whose cutoff
    // promises history it does not hold.
    let copied_sizes: std::collections::HashMap<&str, u64> = files
        .iter()
        .map(|file| (file.path.as_str(), file.bytes))
        .collect();
    for (relative, captured) in &snapshot.journal_lengths {
        match copied_sizes.get(relative.as_str()).copied() {
            Some(bytes) if bytes == *captured => {}
            Some(bytes) => {
                return Err(Error::Encode(format!(
                    "backup copied {bytes} bytes of {relative}, captured at {captured}",
                )))
            }
            None => {
                return Err(Error::Encode(format!(
                    "journal segment {relative} captured at the cutoff was not copied"
                )))
            }
        }
    }
    let references = verify_journal_coverage(
        &temp_path.join("journal"),
        snapshot.node_id,
        snapshot.cutoff_lsn,
    )?;
    let damage = payload_damage(temp_path, &files, &references, |hash| {
        snapshot.layout.blobs().join(loose_blob_path(hash)).exists()
    })?;
    if on_damage == OnDamage::Refuse {
        damage.refuse()?;
    }

    let total_bytes = files.iter().map(|file| file.bytes).sum();
    let manifest = BackupManifest {
        format_version: BACKUP_FORMAT_VERSION,
        source_node_id: snapshot.source_node_id,
        cutoff_lsn: snapshot.cutoff_lsn,
        encrypted: snapshot.encrypted,
        complete: true,
        total_bytes,
        files,
    };
    let encoded = postcard::to_stdvec(&manifest).map_err(|e| Error::Encode(e.to_string()))?;
    let manifest_path = temp_path.join(MANIFEST_FILE);
    let mut manifest_file =
        File::create(&manifest_path).map_err(|e| Error::io(&manifest_path, e))?;
    manifest_file
        .write_all(&encoded)
        .map_err(|e| Error::io(&manifest_path, e))?;
    durability
        .sync_file(&manifest_file)
        .map_err(|e| Error::io(&manifest_path, e))?;
    durability
        .sync_dir(temp_path)
        .map_err(|e| Error::io(temp_path, e))?;
    drop(manifest_file);
    crate::failpoint!("backup.after_manifest_sync");
    crate::failpoint!("backup.before_publish");
    durability
        .atomic_replace(temp_path, final_path)
        .map_err(|e| Error::io(final_path, e))?;
    durability
        .sync_dir(backup_root)
        .map_err(|e| Error::io(backup_root, e))?;
    Ok((manifest, damage))
}

/// Verify a completed bundle in full:
///
/// - every file its manifest names is present and unchanged,
/// - its journal replays without damage or gaps through the cutoff,
/// - every chunk any object in that journal needs is present, and its bytes
///   match the hash it is filed under.
pub fn verify_bundle(bundle: &Path) -> Result<BackupManifest> {
    let (manifest, damage) = inspect_bundle(bundle)?;
    damage.refuse()?;
    Ok(manifest)
}

/// [`verify_bundle`], reporting lost payloads instead of failing on them.
/// Damage to the bundle itself is still an error.
pub fn inspect_bundle(bundle: &Path) -> Result<(BackupManifest, PayloadDamage)> {
    let manifest = read_manifest(bundle)?;
    verify_manifest_files(bundle, &manifest)?;
    if !manifest.files.iter().any(|file| file.path == "node_id") {
        return Err(Error::Encode(
            "backup manifest does not include the node identity".to_string(),
        ));
    }
    let node_id = crate::engine::read_node_id(&safe_join(bundle, "node_id")?)?;
    if node_id.to_string() != manifest.source_node_id {
        return Err(Error::Encode(
            "backup node identity does not match its manifest".to_string(),
        ));
    }
    let references =
        verify_journal_coverage(&bundle.join("journal"), node_id, manifest.cutoff_lsn)?;
    // Older versions copied damaged blobs along, so one may be in the bundle.
    let rotten: HashSet<Blake3> = manifest
        .files
        .iter()
        .filter_map(|file| loose_blob_hash(&file.path).filter(|hash| hash.to_hex() != file.blake3))
        .collect();
    let damage = payload_damage(bundle, &manifest.files, &references, |hash| {
        rotten.contains(hash)
    })?;
    Ok((manifest, damage))
}

/// The name and chunks of every retained object version in a journal.
type References = HashMap<(ObjectId, u64), (String, Vec<Blake3>)>;

/// The hash a path inside a bundle promises, if it is a loose blob's.
fn loose_blob_hash(relative: &str) -> Option<Blake3> {
    let name = relative.strip_prefix("blobs/")?.rsplit('/').next()?;
    Blake3::from_hex(name)
}

fn loose_blob_path(hash: &Blake3) -> PathBuf {
    let hex = hash.to_hex();
    Path::new(&hex[0..2]).join(&hex[2..4]).join(&hex)
}

/// Every chunk `references` needs that `files`, as copied to `root`, cannot
/// supply. `damaged` tells a payload that is there but wrong from one that is
/// gone.
fn payload_damage(
    root: &Path,
    files: &[BackupFile],
    references: &References,
    damaged: impl Fn(&Blake3) -> bool,
) -> Result<PayloadDamage> {
    let mut present: HashSet<Blake3> = files
        .iter()
        .filter_map(|file| loose_blob_hash(&file.path).filter(|hash| hash.to_hex() == file.blake3))
        .collect();
    // Scanning a pack verifies every entry against its own hash.
    let packs = crate::pack::scan_pack_dir_report(&root.join("blobs").join("packs"), &|_| false)?;
    present.extend(packs.entries.into_iter().map(|(hash, ..)| hash));

    let mut lost = BTreeSet::new();
    let mut objects = BTreeSet::new();
    for (name, chunks) in references.values() {
        for hash in chunks.iter().filter(|hash| !present.contains(hash)) {
            lost.insert(hash.to_hex());
            objects.insert(name.clone());
        }
    }
    let (damaged, missing) = lost
        .into_iter()
        .partition(|hex| Blake3::from_hex(hex).is_some_and(|hash| damaged(&hash)));
    Ok(PayloadDamage {
        damaged,
        missing,
        objects: objects.into_iter().collect(),
    })
}

/// Replay a copied journal read-only and require it to end exactly at
/// `cutoff_lsn`, with no damaged frame anywhere, including the tail. Returns
/// the chunks its retained object versions need.
fn verify_journal_coverage(journal: &Path, node_id: NodeId, cutoff_lsn: u64) -> Result<References> {
    let mut references = References::new();
    let outcome = replay_with(
        journal,
        node_id,
        0,
        ReplayPolicy::Strict,
        |lsn, kind, _, payload| {
            match Record::decode(kind, payload, lsn)? {
                Some(Record::ObjectCommit(commit)) => {
                    if let Body::Chunked(chunks) = commit.body {
                        let hashes = chunks.into_iter().map(|chunk| chunk.hash).collect();
                        references
                            .insert((commit.object_id, commit.version), (commit.name, hashes));
                    }
                }
                // A deleted version stays restorable, so it still needs its
                // chunks; only a purge lets go of them.
                Some(Record::ObjectPurge(purge)) => {
                    references.remove(&(purge.object_id, purge.version));
                }
                _ => {}
            }
            Ok(())
        },
    )?;
    if let Some(truncation) = &outcome.truncation {
        return Err(Error::Encode(format!(
            "backup journal is damaged in {} at byte {}",
            truncation.path.display(),
            truncation.offset
        )));
    }
    if !outcome.superseded.is_empty() {
        return Err(Error::Encode(
            "backup journal holds segments beyond its valid history".to_string(),
        ));
    }
    // The cutoff is the last LSN the source had committed, so the copy must
    // end with the next LSN after it. A journal that never committed anything
    // captures cutoff 0 and replays to next LSN 0.
    let reaches_cutoff = outcome.next_lsn == cutoff_lsn.saturating_add(1)
        || (outcome.next_lsn == 0 && cutoff_lsn == 0);
    if !reaches_cutoff {
        return Err(Error::Encode(format!(
            "backup journal ends before lsn {} but its cutoff is {cutoff_lsn}",
            outcome.next_lsn
        )));
    }
    Ok(references)
}

/// Restore a verified bundle into a new or empty directory.
pub fn restore<D>(bundle: &Path, target: &Path, durability: D) -> Result<BackupManifest>
where
    D: Durability + Clone,
{
    let (manifest, _) = restore_with(bundle, target, durability, OnDamage::Refuse)?;
    Ok(manifest)
}

/// [`restore`] with a choice about payloads the bundle does not hold. Nothing
/// is written to `target` if the bundle is refused.
pub fn restore_with<D>(
    bundle: &Path,
    target: &Path,
    durability: D,
    on_damage: OnDamage,
) -> Result<(BackupManifest, PayloadDamage)>
where
    D: Durability + Clone,
{
    let (manifest, damage) = inspect_bundle(bundle)?;
    if on_damage == OnDamage::Refuse {
        damage.refuse()?;
    }
    if target.exists() {
        let mut entries = fs::read_dir(target).map_err(|e| Error::io(target, e))?;
        if entries
            .next()
            .transpose()
            .map_err(|e| Error::io(target, e))?
            .is_some()
        {
            return Err(Error::Encode(format!(
                "restore target must be empty: {}",
                target.display()
            )));
        }
    } else {
        fs::create_dir_all(target).map_err(|e| Error::io(target, e))?;
    }
    crate::durability::keep_to_owner(target);

    let mut copy_buf = vec![0u8; 1024 * 1024];
    let mut created_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut dirty_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for file in &manifest.files {
        if loose_blob_hash(&file.path).is_some_and(|hash| hash.to_hex() != file.blake3) {
            // A rotten payload must not stand where a fresh copy belongs.
            continue;
        }
        let source = safe_join(bundle, &file.path)?;
        let destination = safe_join(target, &file.path)?;
        let (bytes, hash) = copy_file_limited_buffered(
            &source,
            &destination,
            &durability,
            None,
            &mut copy_buf,
            &mut created_dirs,
            &mut dirty_dirs,
        )?;
        if bytes != file.bytes || hash != file.blake3 {
            return Err(Error::Encode(format!(
                "restored file verification failed: {}",
                file.path
            )));
        }
    }
    let manifest_source = bundle.join(MANIFEST_FILE);
    let manifest_destination = target.join(MANIFEST_FILE);
    copy_file_limited_buffered(
        &manifest_source,
        &manifest_destination,
        &durability,
        None,
        &mut copy_buf,
        &mut created_dirs,
        &mut dirty_dirs,
    )?;
    for dir in &dirty_dirs {
        durability.sync_dir(dir).map_err(|e| Error::io(dir, e))?;
    }
    durability
        .sync_dir(target)
        .map_err(|e| Error::io(target, e))?;
    Ok((manifest, damage))
}

fn read_manifest(bundle: &Path) -> Result<BackupManifest> {
    let path = bundle.join(MANIFEST_FILE);
    let bytes = fs::read(&path).map_err(|e| Error::io(&path, e))?;
    let manifest: BackupManifest = postcard::from_bytes(&bytes)
        .map_err(|e| Error::Encode(format!("invalid backup manifest {}: {e}", path.display())))?;
    if manifest.format_version != BACKUP_FORMAT_VERSION || !manifest.complete {
        return Err(Error::Encode(
            "backup manifest is incomplete or has an unsupported version".to_string(),
        ));
    }
    Ok(manifest)
}

fn verify_manifest_files(bundle: &Path, manifest: &BackupManifest) -> Result<()> {
    let mut total_bytes = 0u64;
    let mut seen = BTreeSet::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    for file in &manifest.files {
        if file.path == MANIFEST_FILE || !seen.insert(file.path.as_str()) {
            return Err(Error::Encode(format!(
                "backup manifest contains a duplicate or reserved path: {}",
                file.path
            )));
        }
        let path = safe_join(bundle, &file.path)?;
        let (bytes, hash) = hash_file(&path, &mut buffer)?;
        if bytes != file.bytes || hash != file.blake3 {
            return Err(Error::Encode(format!(
                "backup file verification failed: {}",
                file.path
            )));
        }
        total_bytes = total_bytes.saturating_add(bytes);
    }
    if total_bytes != manifest.total_bytes {
        return Err(Error::Encode(
            "backup byte count does not match manifest".to_string(),
        ));
    }
    Ok(())
}

fn authoritative_files(layout: &crate::engine::Layout) -> Result<Vec<(PathBuf, String)>> {
    let mut files = Vec::new();
    for segment in list_segments(&layout.journal())? {
        let path = segment.path;
        let name = path
            .file_name()
            .ok_or_else(|| Error::Encode("journal segment has no file name".to_string()))?
            .to_string_lossy()
            .to_string();
        files.push((path, format!("journal/{name}")));
    }
    collect_files(&layout.blobs(), "blobs", &mut files)?;
    for (source, relative) in [
        (layout.node_file(), "node_id".to_string()),
        (layout.salt_file(), "SALT".to_string()),
    ] {
        if source.exists() {
            files.push((source, relative));
        }
    }
    files.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(files)
}

fn collect_files(root: &Path, prefix: &str, out: &mut Vec<(PathBuf, String)>) -> Result<()> {
    if !root.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(root).map_err(|e| Error::io(root, e))? {
        let entry = entry.map_err(|e| Error::io(root, e))?;
        let file_type = entry.file_type().map_err(|e| Error::io(root, e))?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let relative = format!("{prefix}/{name}");
        if file_type.is_dir() {
            collect_files(&path, &relative, out)?;
        } else if file_type.is_file() {
            out.push((path, relative));
        }
    }
    Ok(())
}

fn copy_file_limited_buffered(
    source: &Path,
    destination: &Path,
    durability: &impl Durability,
    limit: Option<u64>,
    buffer: &mut [u8],
    created_dirs: &mut BTreeSet<PathBuf>,
    dirty_dirs: &mut BTreeSet<PathBuf>,
) -> Result<(u64, String)> {
    let mut input = File::open(source).map_err(|e| Error::io(source, e))?;
    if let Some(parent) = destination.parent() {
        if !created_dirs.contains(parent) {
            durability
                .create_dir_all(parent)
                .map_err(|e| Error::io(parent, e))?;
            created_dirs.insert(parent.to_path_buf());
        }
        dirty_dirs.insert(parent.to_path_buf());
    }
    let mut output = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(destination)
        .map_err(|e| Error::io(destination, e))?;
    let mut hasher = Blake3Hasher::new();
    let mut bytes = 0u64;
    let mut remaining = limit;
    loop {
        let requested = remaining
            .map(|bytes| bytes.min(buffer.len() as u64) as usize)
            .unwrap_or(buffer.len());
        if requested == 0 {
            break;
        }
        let read = input
            .read(&mut buffer[..requested])
            .map_err(|e| Error::io(source, e))?;
        if read == 0 {
            if let Some(left) = remaining.filter(|left| *left > 0) {
                // A captured length is a promise about what the snapshot
                // holds; a file that ends early cannot keep it.
                return Err(Error::Encode(format!(
                    "{} ended {left} bytes before its captured length",
                    source.display()
                )));
            }
            break;
        }
        output
            .write_all(&buffer[..read])
            .map_err(|e| Error::io(destination, e))?;
        hasher.update(&buffer[..read]);
        bytes = bytes.saturating_add(read as u64);
        if let Some(left) = &mut remaining {
            *left = left.saturating_sub(read as u64);
        }
    }
    durability
        .sync_file(&output)
        .map_err(|e| Error::io(destination, e))?;
    Ok((bytes, hasher.finish().to_hex()))
}

fn hash_file(path: &Path, buffer: &mut [u8]) -> Result<(u64, String)> {
    let mut file = File::open(path).map_err(|e| Error::io(path, e))?;
    let mut hasher = Blake3Hasher::new();
    let mut bytes = 0u64;
    loop {
        let read = file.read(buffer).map_err(|e| Error::io(path, e))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        bytes = bytes.saturating_add(read as u64);
    }
    Ok((bytes, hasher.finish().to_hex()))
}

fn safe_join(root: &Path, relative: &str) -> Result<PathBuf> {
    let path = Path::new(relative);
    if path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(Error::Encode(format!("unsafe backup path: {relative}")));
    }
    Ok(root.join(path))
}

/// Validate the operator-visible bundle name accepted by the daemon API.
pub fn validate_backup_name(name: &str) -> Result<()> {
    let mut components = Path::new(name).components();
    if name.is_empty()
        || name.len() > 128
        || Path::new(name).is_absolute()
        || !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(Error::Encode(
            "backup name must be a relative path without '.' or '..' components".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{create, restore, verify_bundle};
    use crate::durability::PlatformDurability;
    use crate::engine::{init, Engine, EngineConfig};
    use std::io::Cursor;

    #[test]
    fn backup_verifies_and_restores_without_index_or_staging() {
        let vault = tempfile::tempdir().expect("temp vault");
        init(vault.path()).expect("init");
        let (mut engine, _) =
            Engine::open(vault.path(), PlatformDurability, EngineConfig::default()).expect("open");
        engine
            .put(
                "users/a/report.txt",
                Cursor::new(b"durable report".to_vec()),
            )
            .expect("put");

        let backup_root = tempfile::tempdir().expect("backup root");
        let (bundle, manifest) =
            create(&mut engine, backup_root.path(), "snapshot-1").expect("backup");
        assert!(manifest.complete);
        assert_eq!(
            verify_bundle(&bundle).expect("verify").cutoff_lsn,
            manifest.cutoff_lsn
        );

        let target = tempfile::tempdir().expect("restore target");
        let restore_target = target.path().join("vault");
        restore(&bundle, &restore_target, PlatformDurability).expect("restore");
        assert!(!restore_target.join("index.db").exists());
        assert!(!restore_target.join("staging").exists());
        let (restored, _) =
            Engine::open(&restore_target, PlatformDurability, EngineConfig::default())
                .expect("open restored");
        let mut bytes = Vec::new();
        assert_eq!(
            restored
                .get("users/a/report.txt", &mut bytes)
                .expect("read"),
            Some(14)
        );
        assert_eq!(bytes, b"durable report");
    }
}
