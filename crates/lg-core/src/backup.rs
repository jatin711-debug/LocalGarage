//! Verified, ciphertext-preserving directory backups.
//!
//! A backup contains only journal history and immutable payloads. The SQLite
//! index and staging sessions are intentionally excluded because both are
//! derived/transient and are recreated when the target is opened.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::durability::Durability;
use crate::engine::{Engine, MaintenanceHold};
use crate::hash::Blake3Hasher;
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

pub fn create_snapshot<D>(
    snapshot: BackupSnapshot<D>,
    backup_root: &Path,
    name: &str,
) -> Result<(PathBuf, BackupManifest)>
where
    D: Durability + Clone,
{
    validate_backup_name(name)?;
    fs::create_dir_all(backup_root).map_err(|e| Error::io(backup_root, e))?;
    let durability = snapshot.durability.clone();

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

    let mut files = Vec::new();
    let mut copy = |source: &Path, relative: &str, limit: Option<u64>| -> Result<()> {
        let destination = temp_path.join(relative);
        let entry = copy_file_limited(source, &destination, &durability, limit)?;
        files.push(BackupFile {
            path: relative.to_string(),
            bytes: entry.0,
            blake3: entry.1,
        });
        Ok(())
    };

    let journal_paths: BTreeSet<&str> = snapshot
        .journal_lengths
        .iter()
        .map(|(path, _)| path.as_str())
        .collect();
    for (source, relative) in authoritative_files(&snapshot.layout)? {
        // A writer may roll the active journal after the cutoff has been
        // captured. Those later segments are outside this snapshot and must
        // not be published with a manifest whose cutoff predates them.
        if relative.starts_with("journal/") && !journal_paths.contains(relative.as_str()) {
            continue;
        }
        let limit = snapshot
            .journal_lengths
            .iter()
            .find(|(path, _)| path == &relative)
            .map(|(_, bytes)| *bytes);
        copy(&source, &relative, limit)?;
    }
    crate::failpoint!("backup.after_payload_copy");

    // Every captured segment must have been copied at its captured length,
    // and together they must replay cleanly to the cutoff. A segment that
    // vanished or shrank would otherwise publish a bundle whose cutoff
    // promises history it does not hold.
    for (relative, captured) in &snapshot.journal_lengths {
        match files.iter().find(|file| &file.path == relative) {
            Some(file) if file.bytes == *captured => {}
            Some(file) => {
                return Err(Error::Encode(format!(
                    "backup copied {} bytes of {relative}, captured at {captured}",
                    file.bytes
                )))
            }
            None => {
                return Err(Error::Encode(format!(
                    "journal segment {relative} captured at the cutoff was not copied"
                )))
            }
        }
    }
    verify_journal_coverage(
        &temp_path.join("journal"),
        snapshot.node_id,
        snapshot.cutoff_lsn,
    )?;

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
        .sync_dir(&temp_path)
        .map_err(|e| Error::io(&temp_path, e))?;
    drop(manifest_file);
    crate::failpoint!("backup.after_manifest_sync");
    crate::failpoint!("backup.before_publish");
    durability
        .atomic_replace(&temp_path, &final_path)
        .map_err(|e| Error::io(&final_path, e))?;
    durability
        .sync_dir(backup_root)
        .map_err(|e| Error::io(backup_root, e))?;
    Ok((final_path, manifest))
}

/// Read and verify every file named by a completed backup manifest, and that
/// its journal replays without damage or gaps through the manifest's cutoff.
pub fn verify_bundle(bundle: &Path) -> Result<BackupManifest> {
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
    verify_journal_coverage(&bundle.join("journal"), node_id, manifest.cutoff_lsn)?;
    Ok(manifest)
}

/// Replay a copied journal read-only and require it to end exactly at
/// `cutoff_lsn`, with no damaged frame anywhere, including the tail.
fn verify_journal_coverage(journal: &Path, node_id: NodeId, cutoff_lsn: u64) -> Result<()> {
    let outcome = replay_with(
        journal,
        node_id,
        crate::Lsn::MAX,
        ReplayPolicy::Strict,
        |_, _, _, _| Ok(()),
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
    Ok(())
}

/// Restore a verified bundle into a new or empty directory.
pub fn restore<D>(bundle: &Path, target: &Path, durability: D) -> Result<BackupManifest>
where
    D: Durability + Clone,
{
    let manifest = verify_bundle(bundle)?;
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

    for file in &manifest.files {
        let source = safe_join(bundle, &file.path)?;
        let destination = safe_join(target, &file.path)?;
        let (bytes, hash) = copy_file(&source, &destination, &durability)?;
        if bytes != file.bytes || hash != file.blake3 {
            return Err(Error::Encode(format!(
                "restored file verification failed: {}",
                file.path
            )));
        }
    }
    let manifest_source = bundle.join(MANIFEST_FILE);
    let manifest_destination = target.join(MANIFEST_FILE);
    copy_file(&manifest_source, &manifest_destination, &durability)?;
    durability
        .sync_dir(target)
        .map_err(|e| Error::io(target, e))?;
    Ok(manifest)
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
    for file in &manifest.files {
        if file.path == MANIFEST_FILE || !seen.insert(file.path.as_str()) {
            return Err(Error::Encode(format!(
                "backup manifest contains a duplicate or reserved path: {}",
                file.path
            )));
        }
        let path = safe_join(bundle, &file.path)?;
        let (bytes, hash) = hash_file(&path)?;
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
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let relative = format!("{prefix}/{name}");
        if path.is_dir() {
            collect_files(&path, &relative, out)?;
        } else if path.is_file() {
            out.push((path, relative));
        }
    }
    Ok(())
}

fn copy_file(
    source: &Path,
    destination: &Path,
    durability: &impl Durability,
) -> Result<(u64, String)> {
    copy_file_limited(source, destination, durability, None)
}

fn copy_file_limited(
    source: &Path,
    destination: &Path,
    durability: &impl Durability,
    limit: Option<u64>,
) -> Result<(u64, String)> {
    let mut input = File::open(source).map_err(|e| Error::io(source, e))?;
    if let Some(parent) = destination.parent() {
        durability
            .create_dir_all(parent)
            .map_err(|e| Error::io(parent, e))?;
    }
    let mut output = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(destination)
        .map_err(|e| Error::io(destination, e))?;
    let mut hasher = Blake3Hasher::new();
    // Keep the copy buffer on the heap. A 1 MiB stack allocation overflows the
    // default main-thread stack on Windows before backup failpoints can run.
    let mut buffer = vec![0u8; 1024 * 1024];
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
    if let Some(parent) = destination.parent() {
        durability
            .sync_dir(parent)
            .map_err(|e| Error::io(parent, e))?;
    }
    Ok((bytes, hasher.finish().to_hex()))
}

fn hash_file(path: &Path) -> Result<(u64, String)> {
    let mut file = File::open(path).map_err(|e| Error::io(path, e))?;
    let mut hasher = Blake3Hasher::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut bytes = 0u64;
    loop {
        let read = file.read(&mut buffer).map_err(|e| Error::io(path, e))?;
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
