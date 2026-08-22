//! Counters, rendered as Prometheus text.
//!
//! Hand-rolled rather than pulled from a metrics framework: seven atomics do not
//! justify a dependency in a binary that has to run comfortably on a Raspberry
//! Pi.

use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Default)]
pub struct Metrics {
    pub requests: AtomicU64,
    pub puts: AtomicU64,
    pub gets: AtomicU64,
    pub deletes: AtomicU64,
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
    pub errors: AtomicU64,
    pub auth_successes: AtomicU64,
    pub auth_failures: AtomicU64,
    pub auth_rate_limited: AtomicU64,
    pub replay_truncations: AtomicU64,
    pub scrub_corrupt: AtomicU64,
    pub scrub_repairs: AtomicU64,
    pub gc_outcomes: AtomicU64,
    pub pack_outcomes: AtomicU64,
    pub compaction_outcomes: AtomicU64,
    pub backup_outcomes: AtomicU64,
    pub active_sessions: AtomicU64,
    pub staging_bytes: AtomicU64,
    pub logical_usage_bytes: AtomicU64,
    pub physical_capacity_bytes: AtomicU64,
    pub physical_used_bytes: AtomicU64,
    pub physical_available_bytes: AtomicU64,
    pub replication_lag_lsn: AtomicU64,
    pub replication_resync_required: AtomicU64,
    pub diagnostic_healthy: AtomicU64,
    pub thumbnail_cache_hits: AtomicU64,
    pub thumbnail_cache_misses: AtomicU64,
    pub thumbnail_cache_entries: AtomicU64,
    pub thumbnail_cache_bytes: AtomicU64,
    pub diagnostics_cache_hits: AtomicU64,
    pub diagnostics_cache_misses: AtomicU64,
}

impl Metrics {
    pub fn incr(counter: &AtomicU64, by: u64) {
        counter.fetch_add(by, Ordering::Relaxed);
    }

    pub fn render(&self, node_id: &str, uptime_secs: u64) -> String {
        let mut out = String::with_capacity(1024);
        let load = |c: &AtomicU64| c.load(Ordering::Relaxed);

        let _ = writeln!(
            out,
            "# HELP lg_uptime_seconds Seconds since this process started."
        );
        let _ = writeln!(out, "# TYPE lg_uptime_seconds gauge");
        let _ = writeln!(out, "lg_uptime_seconds{{node=\"{node_id}\"}} {uptime_secs}");

        for (name, help, value) in [
            (
                "lg_requests_total",
                "Requests handled.",
                load(&self.requests),
            ),
            ("lg_puts_total", "Objects committed.", load(&self.puts)),
            ("lg_gets_total", "Objects served.", load(&self.gets)),
            (
                "lg_deletes_total",
                "Objects tombstoned.",
                load(&self.deletes),
            ),
            ("lg_bytes_in_total", "Bytes accepted.", load(&self.bytes_in)),
            ("lg_bytes_out_total", "Bytes served.", load(&self.bytes_out)),
            (
                "lg_errors_total",
                "Requests answered with an error.",
                load(&self.errors),
            ),
            (
                "lg_auth_successes_total",
                "Successful authentications.",
                load(&self.auth_successes),
            ),
            (
                "lg_auth_failures_total",
                "Failed authentications.",
                load(&self.auth_failures),
            ),
            (
                "lg_auth_rate_limited_total",
                "Authentication requests rejected by rate limits.",
                load(&self.auth_rate_limited),
            ),
            (
                "lg_journal_replay_truncations_total",
                "Journal replay truncation events.",
                load(&self.replay_truncations),
            ),
            (
                "lg_scrub_corrupt_total",
                "Corrupt payloads found by scrub.",
                load(&self.scrub_corrupt),
            ),
            (
                "lg_scrub_repairs_total",
                "Payload repairs completed.",
                load(&self.scrub_repairs),
            ),
            (
                "lg_gc_outcomes_total",
                "Completed garbage collection runs.",
                load(&self.gc_outcomes),
            ),
            (
                "lg_pack_outcomes_total",
                "Completed packing runs.",
                load(&self.pack_outcomes),
            ),
            (
                "lg_compaction_outcomes_total",
                "Completed compaction runs.",
                load(&self.compaction_outcomes),
            ),
            (
                "lg_backup_outcomes_total",
                "Completed backup outcomes.",
                load(&self.backup_outcomes),
            ),
            (
                "lg_thumbnail_cache_hits_total",
                "Thumbnail memory-cache hits.",
                load(&self.thumbnail_cache_hits),
            ),
            (
                "lg_thumbnail_cache_misses_total",
                "Thumbnail memory-cache misses.",
                load(&self.thumbnail_cache_misses),
            ),
            (
                "lg_diagnostics_cache_hits_total",
                "Diagnostics cache hits.",
                load(&self.diagnostics_cache_hits),
            ),
            (
                "lg_diagnostics_cache_misses_total",
                "Diagnostics cache misses.",
                load(&self.diagnostics_cache_misses),
            ),
        ] {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} counter");
            let _ = writeln!(out, "{name}{{node=\"{node_id}\"}} {value}");
        }

        for (name, help, value) in [
            (
                "lg_active_sessions",
                "Active upload sessions.",
                load(&self.active_sessions),
            ),
            (
                "lg_staging_bytes",
                "Bytes in staging.",
                load(&self.staging_bytes),
            ),
            (
                "lg_logical_usage_bytes",
                "Logical plaintext usage.",
                load(&self.logical_usage_bytes),
            ),
            (
                "lg_physical_capacity_bytes",
                "Filesystem capacity.",
                load(&self.physical_capacity_bytes),
            ),
            (
                "lg_physical_used_bytes",
                "Filesystem space in use.",
                load(&self.physical_used_bytes),
            ),
            (
                "lg_physical_available_bytes",
                "Filesystem available space.",
                load(&self.physical_available_bytes),
            ),
            (
                "lg_replication_lag_lsn",
                "Replication lag in LSNs.",
                load(&self.replication_lag_lsn),
            ),
            (
                "lg_replication_resync_required",
                "Replication full-resync state.",
                load(&self.replication_resync_required),
            ),
            (
                "lg_diagnostic_healthy",
                "Whether the last diagnostic snapshot was healthy.",
                load(&self.diagnostic_healthy),
            ),
            (
                "lg_thumbnail_cache_entries",
                "Thumbnail entries currently held in memory.",
                load(&self.thumbnail_cache_entries),
            ),
            (
                "lg_thumbnail_cache_bytes",
                "Weighted thumbnail bytes currently held in memory.",
                load(&self.thumbnail_cache_bytes),
            ),
        ] {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} gauge");
            let _ = writeln!(out, "{name}{{node=\"{node_id}\"}} {value}");
        }

        out
    }
}
