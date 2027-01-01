//! The background scrub: when it runs, how fast, and what it remembers.
//!
//! The schedule counts from the last *completed* pass, which is kept in
//! `cache/last-scrub.json` so that restarting the daemon neither starts a new
//! pass nor forgets damage that was found. The file is a derived artifact:
//! without it the next pass simply starts sooner.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lg_core::durability::Durability as _;
use lg_core::engine::{Pace, ScrubReport};
use serde::{Deserialize, Serialize};

use crate::metrics::Metrics;
use crate::AppState;

/// Time between two passes. Rot is a matter of months, and a pass keeps the
/// disk awake for as long as it runs.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// DESIGN.md "Constants to fix": slow enough that people do not notice.
pub const DEFAULT_BYTES_PER_SECOND: u64 = 10_000_000;

/// A pass never starts right away: a machine that was just switched on has
/// better things to do with its disk.
const STARTUP_DELAY: Duration = Duration::from_secs(10 * 60);

/// Wait before trying again after a pass that failed.
const RETRY_DELAY: Duration = Duration::from_secs(60 * 60);

/// The most recent pass that ran to its end.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletedScrub {
    pub finished_at_unix_ms: u64,
    pub report: ScrubReport,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn record_path(state: &AppState) -> PathBuf {
    state.data_root().join("cache").join("last-scrub.json")
}

/// What an earlier run of the daemon recorded, if it can still be read.
pub(crate) fn load_last(data_root: &std::path::Path) -> Option<CompletedScrub> {
    let bytes = std::fs::read(data_root.join("cache").join("last-scrub.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Scrub the whole store on this thread, which must be allowed to block.
///
/// The engine is locked only to set the scrub up and to hold maintenance off
/// for the short confirmation at the end; writes, garbage collection and
/// compaction go on while the payloads are read.
pub fn run(state: &AppState, bytes_per_second: Option<u64>) -> lg_core::Result<ScrubReport> {
    let engine = state.engine();
    let scrubber = engine.lock().scrubber();
    let pace = Pace::new(bytes_per_second, state.stopping());
    let report = scrubber.run(pace, || engine.lock().hold_maintenance())?;
    Metrics::incr(
        &state.metrics().scrub_corrupt,
        (report.corrupt.len()
            + report.packed_corrupt.len()
            + report.missing.len()
            + report.inline_corrupt.len()
            + report.journal_damage.len()) as u64,
    );
    let completed = CompletedScrub {
        finished_at_unix_ms: now_ms(),
        report: report.clone(),
    };
    if let Err(error) = persist(state, &completed) {
        tracing::warn!(%error, "could not record the completed scrub; it will run again after a restart");
    }
    state.cache().store_last_scrub(completed);
    Ok(report)
}

fn persist(state: &AppState, completed: &CompletedScrub) -> std::io::Result<()> {
    let path = record_path(state);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let encoded = serde_json::to_vec(completed).map_err(std::io::Error::other)?;
    state.durability().write_file_atomic(&path, &encoded)
}

/// How long until the next pass is due.
fn due_in(last: Option<&CompletedScrub>, interval: Duration, now_ms: u64) -> Duration {
    // A time in the future means the clock was set back since; it says
    // nothing about how long ago the pass was.
    let since = last
        .and_then(|last| now_ms.checked_sub(last.finished_at_unix_ms))
        .map(Duration::from_millis);
    since.map_or(Duration::ZERO, |since| interval.saturating_sub(since))
}

/// Scrub every `interval` until shutdown.
pub(crate) async fn worker(
    state: AppState,
    interval: Duration,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    let mut wait = due_in(state.cache().last_scrub().as_ref(), interval, now_ms())
        .max(STARTUP_DELAY.min(interval));
    loop {
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = shutdown.recv() => break,
        }
        let rate = state.config().scrub_bytes_per_second;
        let worker_state = state.clone();
        wait = match tokio::task::spawn_blocking(move || run(&worker_state, rate)).await {
            Ok(Ok(report)) => {
                if report.is_clean() {
                    tracing::info!(
                        blobs = report.blobs_checked + report.packed_blobs_checked,
                        "scrub: every payload is intact"
                    );
                } else {
                    tracing::error!(
                        corrupt = ?report.corrupt,
                        packed_corrupt = ?report.packed_corrupt,
                        missing = ?report.missing,
                        journal_damage = ?report.journal_damage,
                        strays = ?report.strays,
                        "scrub: damage found"
                    );
                    repair_from_primary(&state, &report).await;
                }
                interval
            }
            Ok(Err(lg_core::Error::ScrubStopped)) => break,
            Ok(Err(error)) => {
                tracing::warn!(%error, "scrub failed");
                RETRY_DELAY.min(interval)
            }
            Err(error) => {
                tracing::warn!(%error, "scrub task panicked");
                RETRY_DELAY.min(interval)
            }
        };
    }
}

/// A follower can fetch an intact copy of what it lost from its primary.
async fn repair_from_primary(state: &AppState, report: &ScrubReport) {
    let Some(primary) = state
        .config()
        .follow
        .as_ref()
        .filter(|_| state.is_replica())
    else {
        return;
    };
    let Ok(client) = crate::replication::create_replication_client(primary) else {
        return;
    };
    for hash in &report.corrupt {
        let mut request = client.get(format!(
            "{}/v1/blobs/{}",
            primary.primary_url.trim_end_matches('/'),
            hash.to_hex()
        ));
        if let Some(token) = &primary.token {
            request = request.bearer_auth(token);
        }
        let Ok(response) = request.send().await else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let Ok(bytes) = response.bytes().await else {
            continue;
        };
        let engine = state.engine();
        let hash = *hash;
        let repaired =
            tokio::task::spawn_blocking(move || engine.lock().repair_blob(&hash, &bytes)).await;
        if matches!(repaired, Ok(Ok(()))) {
            tracing::info!(hash = %hash.to_hex(), "repaired a damaged payload from the primary");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schedule_counts_from_the_last_completed_pass() {
        let hour = Duration::from_secs(3600);
        let at = |finished_at_unix_ms| CompletedScrub {
            finished_at_unix_ms,
            report: ScrubReport::default(),
        };
        let now = 100 * 3_600_000;
        assert_eq!(due_in(None, hour, now), Duration::ZERO);
        assert_eq!(
            due_in(Some(&at(now - 600_000)), hour, now),
            hour - Duration::from_secs(600)
        );
        assert_eq!(
            due_in(Some(&at(now - 7_200_000)), hour, now),
            Duration::ZERO
        );
        assert_eq!(
            due_in(Some(&at(now + 1)), hour, now),
            Duration::ZERO,
            "a clock that was set back must not postpone it"
        );
    }
}
