//! Sanitized operator diagnostics shared by API, CLI, dashboard, and TUI.

use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;

use serde::Serialize;

use crate::AppState;
use lg_core::durability::Durability;

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticSnapshot {
    pub status: String,
    pub node_id: String,
    pub role: String,
    pub journal_first_lsn: u64,
    pub journal_last_lsn: Option<u64>,
    pub next_lsn: u64,
    pub sqlite_cursor: Option<u64>,
    pub checkpoint_lsn: Option<u64>,
    pub journal_segments: u64,
    pub journal_bytes: u64,
    pub recovery_state: String,
    pub journal_truncated: bool,
    pub recovery_records_applied: u64,
    pub index_integrity: String,
    pub live_objects: u64,
    pub logical_bytes: u64,
    pub accounts: u64,
    pub enabled_accounts: u64,
    pub allocated_quota_bytes: u64,
    pub logical_usage_bytes: u64,
    pub physical_capacity_bytes: u64,
    pub physical_used_bytes: u64,
    pub physical_available_bytes: u64,
    pub loose_blobs_checked: u64,
    pub packed_blobs_checked: u64,
    pub corrupt_payloads: u64,
    pub missing_payloads: u64,
    pub stray_payloads: u64,
    /// Closed journal segments the last scrub could not read to their end.
    pub damaged_journal_segments: u64,
    /// When the scrub behind the payload counts finished. `None` if no scrub
    /// has completed yet, in which case those counts say nothing.
    pub last_scrub_unix_ms: Option<u64>,
    pub active_sessions: u64,
    pub staging_entries: u64,
    pub encrypted: bool,
    pub durability: String,
    /// The data directory's filesystem as the platform names it (`ntfs`,
    /// `ext4`, `apfs`, `nfs`, `exfat`, or `unknown`).
    pub filesystem_type: String,
    /// `local`, `network`, `fat`, or `unknown`. Only `local` is a filesystem
    /// the engine's durability guarantees were designed for.
    pub filesystem_class: String,
    /// Limitations of that filesystem, empty when there are none.
    pub filesystem_warnings: Vec<String>,
    pub lock_status: String,
    pub backup_root_same_filesystem: bool,
    /// Records this node is behind its primary (on a follower), or the
    /// slowest recently seen follower is behind this node (on a primary).
    /// `None` when there is nothing to compare against.
    pub replication_lag_lsn: Option<u64>,
    pub resync_required: bool,
    /// The follower worker's last observed state, on a node that pulls from
    /// a primary.
    pub replication: Option<crate::replication::FollowerStatus>,
}

/// Return a short-lived cached snapshot when one is available, otherwise
/// rebuild fast metadata using the last completed scrub report.
///
/// This never scrubs: reading every payload can take hours, and dashboards ask
/// for diagnostics as soon as they open. `last_scrub_unix_ms` is `None` until
/// a first scrub has finished.
///
/// Diagnostics are derived observations, not authority. The cache is safe to
/// discard and a caller that needs an immediate payload scrub can use
/// [`collect_fresh`].
pub fn collect(state: &AppState) -> lg_core::Result<DiagnosticSnapshot> {
    if let Some(snapshot) = state.cache().diagnostics() {
        return Ok((*snapshot).clone());
    }

    snapshot(state)
}

/// Run the complete diagnostic scan (including a full payload scrub) and
/// replace the short-lived cached view.
pub fn collect_fresh(state: &AppState) -> lg_core::Result<DiagnosticSnapshot> {
    // One full scan at a time. Callers that queue behind a scan share its
    // result instead of stacking scrubs on the same disk.
    let (_scan, finished_meanwhile) = state.cache().begin_diagnostics_scan();
    if finished_meanwhile {
        if let Some(snapshot) = state.cache().diagnostics() {
            return Ok((*snapshot).clone());
        }
    }
    // Scrub already proves every retained manifest's chunks are present, so
    // the referenced set is not hashed a second time here.
    crate::scrub::run(state, None)?;
    snapshot(state)
}

/// Build a snapshot around the last completed scrub and cache it.
fn snapshot(state: &AppState) -> lg_core::Result<DiagnosticSnapshot> {
    let reader = state.reader();
    let data_root = state.data_root().to_path_buf();
    let backup_root = state.backups().root().to_path_buf();
    let accounts = state.tokens().read().accounts().to_vec();
    let (stats, integrity, cursor, checkpoint, usage) = {
        let index = reader.index_reader()?;
        let stats = index.stats()?;
        let integrity = index.integrity_check(true)?;
        let cursor = index.last_applied_lsn()?;
        let checkpoint = index.checkpoint_lsn()?;
        let usage = account_usage(&index, &accounts)?;
        (stats, integrity, cursor, checkpoint, usage)
    };
    let volume = reader.volume_stats()?;
    let (next_lsn, first_lsn, encrypted, durability) = {
        let engine = state.engine();
        let guard = engine.lock();
        (
            guard.next_lsn(),
            guard.journal_history_floor()?,
            guard.is_encrypted(),
            guard.durability().describe().to_string(),
        )
    };
    let filesystem = lg_core::durability::probe_filesystem(&data_root);
    let segments = journal_stats(&data_root.join("journal"))?;
    let (staging_entries, staging_bytes) = staging_stats(&data_root.join("staging"))?;
    let recovery = state.recovery();
    let (last_scrub_unix_ms, scrub) = match state.cache().last_scrub() {
        Some(completed) => (Some(completed.finished_at_unix_ms), completed.report),
        None => (None, lg_core::engine::ScrubReport::default()),
    };
    let missing_payloads = scrub.missing.len() as u64;
    let enabled_accounts = accounts.iter().filter(|account| account.enabled).count() as u64;
    let status = if integrity == "ok"
        && scrub.is_clean()
        && missing_payloads == 0
        && scrub.strays.is_empty()
    {
        "healthy"
    } else {
        "degraded"
    };
    let checkpoint_lsn = checkpoint;
    let follower = (state.config().follow.is_some() && state.is_replica())
        .then(|| state.replication().follower_status());
    let (replication_lag_lsn, resync_required) = match &follower {
        Some(status) => (
            status
                .source_next_lsn
                .map(|source| source.saturating_sub(next_lsn)),
            status.state == crate::replication::FollowerState::ResyncRequired,
        ),
        None => (
            state
                .replication()
                .slowest_follower_lsn()
                .map(|follower| next_lsn.saturating_sub(follower)),
            false,
        ),
    };
    let snapshot = DiagnosticSnapshot {
        status: status.to_string(),
        node_id: state.node_id().to_string(),
        role: state.role().to_string(),
        journal_first_lsn: first_lsn,
        journal_last_lsn: next_lsn.checked_sub(1),
        next_lsn,
        sqlite_cursor: cursor,
        checkpoint_lsn,
        journal_segments: segments.0,
        journal_bytes: segments.1,
        recovery_state: if recovery.journal_truncated {
            "truncated"
        } else if recovery.records_applied > 0 {
            "replayed"
        } else {
            "clean"
        }
        .to_string(),
        journal_truncated: recovery.journal_truncated,
        recovery_records_applied: recovery.records_applied,
        index_integrity: integrity,
        live_objects: stats.live_objects,
        logical_bytes: stats.logical_bytes,
        accounts: accounts.len() as u64,
        enabled_accounts,
        allocated_quota_bytes: accounts.iter().filter_map(|a| a.quota_bytes).sum(),
        logical_usage_bytes: usage,
        physical_capacity_bytes: volume.capacity_bytes,
        physical_used_bytes: volume.used_bytes,
        physical_available_bytes: volume.available_bytes,
        loose_blobs_checked: scrub.blobs_checked,
        packed_blobs_checked: scrub.packed_blobs_checked,
        corrupt_payloads: (scrub.corrupt.len()
            + scrub.packed_corrupt.len()
            + scrub.inline_corrupt.len()) as u64,
        missing_payloads,
        stray_payloads: scrub.strays.len() as u64,
        damaged_journal_segments: scrub.journal_damage.len() as u64,
        last_scrub_unix_ms,
        active_sessions: stats.active_sessions,
        staging_entries,
        encrypted,
        durability,
        filesystem_warnings: filesystem.warnings(),
        filesystem_class: filesystem.class.as_str().to_string(),
        filesystem_type: filesystem.fs_type,
        lock_status: "held by daemon".to_string(),
        backup_root_same_filesystem: same_filesystem(&data_root, &backup_root),
        replication_lag_lsn,
        resync_required,
        replication: follower,
    };
    state
        .metrics()
        .active_sessions
        .store(snapshot.active_sessions, Ordering::Relaxed);
    state
        .metrics()
        .logical_usage_bytes
        .store(snapshot.logical_usage_bytes, Ordering::Relaxed);
    state
        .metrics()
        .physical_capacity_bytes
        .store(snapshot.physical_capacity_bytes, Ordering::Relaxed);
    state
        .metrics()
        .physical_used_bytes
        .store(snapshot.physical_used_bytes, Ordering::Relaxed);
    state
        .metrics()
        .physical_available_bytes
        .store(snapshot.physical_available_bytes, Ordering::Relaxed);
    state
        .metrics()
        .staging_bytes
        .store(staging_bytes, Ordering::Relaxed);
    state
        .metrics()
        .diagnostic_healthy
        .store(u64::from(snapshot.status == "healthy"), Ordering::Relaxed);
    state
        .cache()
        .store_diagnostics(std::sync::Arc::new(snapshot.clone()));
    Ok(snapshot)
}

fn account_usage(
    index: &lg_core::index::IndexReader,
    accounts: &[crate::auth::Account],
) -> lg_core::Result<u64> {
    accounts.iter().try_fold(0u64, |total, account| {
        index
            .logical_usage(&format!("users/{}/", account.id))
            .map(|value| total.saturating_add(value))
    })
}

fn journal_stats(path: &Path) -> lg_core::Result<(u64, u64)> {
    let mut count = 0u64;
    let mut bytes = 0u64;
    if !path.exists() {
        return Ok((0, 0));
    }
    for entry in fs::read_dir(path).map_err(|e| lg_core::Error::io(path, e))? {
        let entry = entry.map_err(|e| lg_core::Error::io(path, e))?;
        let metadata = entry
            .metadata()
            .map_err(|e| lg_core::Error::io(entry.path(), e))?;
        if metadata.is_file() {
            count = count.saturating_add(1);
            bytes = bytes.saturating_add(metadata.len());
        }
    }
    Ok((count, bytes))
}

fn staging_stats(path: &Path) -> lg_core::Result<(u64, u64)> {
    if !path.exists() {
        return Ok((0, 0));
    }
    let mut entries = 0u64;
    let mut bytes = 0u64;
    for entry in fs::read_dir(path).map_err(|e| lg_core::Error::io(path, e))? {
        let entry = entry.map_err(|e| lg_core::Error::io(path, e))?;
        entries = entries.saturating_add(1);
        let metadata = entry
            .metadata()
            .map_err(|e| lg_core::Error::io(entry.path(), e))?;
        if metadata.is_dir() {
            bytes = bytes.saturating_add(directory_bytes(&entry.path())?);
        } else {
            bytes = bytes.saturating_add(metadata.len());
        }
    }
    Ok((entries, bytes))
}

fn directory_bytes(path: &Path) -> lg_core::Result<u64> {
    if !path.exists() {
        return Ok(0);
    }
    let mut total = 0u64;
    for entry in fs::read_dir(path).map_err(|e| lg_core::Error::io(path, e))? {
        let entry = entry.map_err(|e| lg_core::Error::io(path, e))?;
        let metadata = entry
            .metadata()
            .map_err(|e| lg_core::Error::io(entry.path(), e))?;
        if metadata.is_dir() {
            total = total.saturating_add(directory_bytes(&entry.path())?);
        } else {
            total = total.saturating_add(metadata.len());
        }
    }
    Ok(total)
}

fn same_filesystem(data_root: &Path, backup_root: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let existing = |path: &Path| {
            let mut candidate = path.to_path_buf();
            while !candidate.exists() {
                if !candidate.pop() {
                    return None;
                }
            }
            fs::metadata(candidate).ok().map(|metadata| metadata.dev())
        };
        if let (Some(data_device), Some(backup_device)) =
            (existing(data_root), existing(backup_root))
        {
            return data_device == backup_device;
        }
    }

    #[cfg(windows)]
    {
        use std::path::Component;
        let prefix = |path: &Path| {
            path.components().find_map(|component| match component {
                Component::Prefix(prefix) => {
                    Some(prefix.as_os_str().to_string_lossy().into_owned())
                }
                _ => None,
            })
        };
        if let (Some(data_prefix), Some(backup_prefix)) = (prefix(data_root), prefix(backup_root)) {
            return data_prefix.eq_ignore_ascii_case(&backup_prefix);
        }
    }

    backup_root.starts_with(data_root)
}
