//! Order of work shared by the background indexers.

use std::collections::HashMap;
use std::time::Duration;

use lg_core::index::ObjectVersion;
use lg_core::Blake3;
use parking_lot::Mutex;

/// Most objects a background indexer lists at once. Finding pending objects
/// reads the whole library, so doing it for every few of them would dominate
/// the indexing of a large one.
pub(crate) const BATCH: usize = 512;
/// How long a background indexer works through one list before it makes a new
/// one, so that new uploads, which go first, do not wait for a slow model.
pub(crate) const BATCH_TIME: Duration = Duration::from_secs(10);

/// What one batch of a background indexer did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Objects indexed.
    pub done: usize,
    /// The batch ended at a limit, so there may be more to do right away.
    pub more: bool,
}

/// Contents whose last indexing attempt failed, by order of failure.
///
/// They go to the back of the queue, so a file that always fails cannot block
/// the others. Held in memory only: after a restart each is tried again.
#[derive(Default)]
pub(crate) struct FailedLast(Mutex<HashMap<Blake3, u64>>);

impl FailedLast {
    /// How many pending objects to list for a batch of `limit`. This looks past
    /// the failed ones, so there is always something else to try.
    pub(crate) fn window(&self, limit: usize) -> usize {
        limit.saturating_add(self.0.lock().len())
    }

    /// Up to `limit` of the `pending` objects, which are the result of listing
    /// at most `window`, with those that failed most recently last.
    pub(crate) fn next_batch(
        &self,
        mut pending: Vec<ObjectVersion>,
        window: usize,
        limit: usize,
    ) -> Vec<ObjectVersion> {
        let mut failed = self.0.lock();
        if pending.len() < window {
            // This is everything pending, so forget failures that are gone.
            failed.retain(|hash, _| pending.iter().any(|p| p.content_hash == *hash));
        }
        pending.sort_by_key(|p| failed.get(&p.content_hash).copied().unwrap_or(0));
        pending.truncate(limit);
        pending
    }

    pub(crate) fn record_failure(&self, content: Blake3) {
        let mut failed = self.0.lock();
        let last = failed.values().copied().max().unwrap_or(0);
        failed.insert(content, last + 1);
    }

    pub(crate) fn record_success(&self, content: Blake3) {
        self.0.lock().remove(&content);
    }
}
