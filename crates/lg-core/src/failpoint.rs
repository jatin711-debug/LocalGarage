//! Failpoints: named places the engine can be told to die.
//!
//! Compiled out entirely unless the `failpoints` feature is on, so the shipping
//! binary carries no cost and no risk. With the feature on, `LG_FAILPOINTS`
//! arms them:
//!
//! ```text
//! LG_FAILPOINTS="journal.after_sync=abort"
//! LG_FAILPOINTS="engine.after_commit_point=abort:3;blob.after_link=panic"
//! ```
//!
//! `abort` calls [`std::process::abort`], which runs no destructors and flushes
//! nothing. That is the point: it is the closest a process can get to being
//! killed by the kernel, which is the failure the whole design is built around.
//! A graceful shutdown proves nothing.

/// Every failpoint the engine declares.
///
/// The crash harness iterates this, so a new failpoint is automatically covered
/// the moment it is added here.
pub const ALL: &[&str] = &[
    // Journal: either side of the commit point.
    "journal.before_append",
    "journal.after_append",
    "journal.after_sync",
    "journal.after_roll",
    // Repairing the tail: the cut bytes are kept, the segment not yet cut.
    "journal.after_tail_kept",
    // Salvage: a segment beyond the damage renamed, the damage not yet cut.
    "journal.after_segment_set_aside",
    // Blob store: bytes durable but not yet addressable, then addressable.
    "blob.after_stage_write",
    "blob.after_seal",
    "blob.after_link",
    // The window that matters most: the object exists, the index does not know.
    "engine.after_commit_point",
    "engine.before_session_cleanup",
    // Group commit: appended but not synced, synced but not visible, visible.
    "group.before_sync",
    "group.after_sync",
    "group.after_index_commit",
    // Index materialization.
    "index.before_apply",
    "index.after_apply",
    // Derived sort dates: moving files after reading photo dates, and filling
    // in an index from an older version.
    "index.during_photo_dates",
    "index.during_upgrade",
    // Physical orphan discovery and reclamation, with an index claim held.
    "gc.after_orphan_discovery",
    "gc.before_unlink",
    "gc.after_unlink",
    // Replication & Peer Repair boundaries.
    "replication.before_chunk_link",
    "replication.after_chunk_link",
    "replication.after_journal_sync",
    "replication.after_index_apply",
    "blob.before_repair_link",
    "blob.after_repair_link",
    // Journal compaction ordering boundaries.
    "compact.after_journal_sync",
    "compact.after_index_apply",
    "compact.before_segment_remove",
    // Pack compaction & aggregation boundaries.
    "pack.after_write",
    "pack.after_index_insert",
    "pack.before_loose_unlink",
    "pack.compact.after_write",
    "pack.compact.after_index_insert",
    "pack.compact.before_old_remove",
    "pack.compact.before_pack_remove",
    // Verified backup boundaries.
    "backup.after_cutoff_capture",
    "backup.after_payload_copy",
    "backup.after_manifest_sync",
    "backup.before_publish",
    // Node initialization: identity is either absent or complete.
    "init.after_salt",
    "init.after_node_id",
];

/// Evaluate a failpoint by name.
///
/// Prefer the [`crate::failpoint!`] macro, which compiles to nothing when the
/// feature is off.
#[cfg(not(feature = "failpoints"))]
#[inline(always)]
pub fn eval(_name: &str) {}

#[cfg(feature = "failpoints")]
pub use armed::eval;

#[cfg(feature = "failpoints")]
mod armed {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::OnceLock;

    #[derive(Debug, Clone, Copy)]
    enum Action {
        Abort,
        Panic,
    }

    struct Point {
        action: Action,
        /// Hits remaining before this point fires. Zero means it already has.
        countdown: AtomicU64,
    }

    static POINTS: OnceLock<HashMap<String, Point>> = OnceLock::new();

    pub fn eval(name: &str) {
        let points =
            POINTS.get_or_init(|| parse(&std::env::var("LG_FAILPOINTS").unwrap_or_default()));
        let Some(point) = points.get(name) else {
            return;
        };

        // The harness drives one workload per process, so a plain load-then-
        // decrement is enough here; this is not meant to be exact under
        // concurrent hits.
        if point.countdown.load(Ordering::SeqCst) == 0 {
            return;
        }
        if point.countdown.fetch_sub(1, Ordering::SeqCst) != 1 {
            return;
        }

        match point.action {
            Action::Abort => {
                eprintln!("failpoint {name}: aborting");
                std::process::abort();
            }
            Action::Panic => panic!("failpoint {name}: panicking"),
        }
    }

    /// `name=action[:count]` entries separated by `;`. Count defaults to 1.
    fn parse(spec: &str) -> HashMap<String, Point> {
        let mut points = HashMap::new();
        for entry in spec.split(';').map(str::trim).filter(|e| !e.is_empty()) {
            let Some((name, rest)) = entry.split_once('=') else {
                continue;
            };
            let (action, count) = match rest.split_once(':') {
                Some((action, count)) => (action, count.parse().unwrap_or(1)),
                None => (rest, 1),
            };
            let action = match action.trim() {
                "abort" => Action::Abort,
                "panic" => Action::Panic,
                other => {
                    eprintln!("failpoint {name}: unknown action {other}, ignoring");
                    continue;
                }
            };
            points.insert(
                name.trim().to_string(),
                Point {
                    action,
                    countdown: AtomicU64::new(count.max(1)),
                },
            );
        }
        points
    }
}

/// Evaluate a named failpoint. Compiles to nothing without the feature.
#[macro_export]
macro_rules! failpoint {
    ($name:literal) => {
        $crate::failpoint::eval($name)
    };
}
