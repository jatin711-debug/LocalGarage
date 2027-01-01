//! Group commit for the daemon's write paths.
//!
//! Concurrent commits share one journal fsync. A committer queues its commit
//! and then either waits or, if no batch is running, leads one: it takes the
//! commits queued at that moment, runs them under the engine inside one group
//! ([`lg_core::engine::Engine::begin_group`]), makes the group durable with one
//! fsync ([`lg_core::engine::Engine::finish_group`]), and only then settles
//! every commit's result. Commits that arrive while a batch syncs queue for the
//! next one, so the fsync rate stays bounded however many clients write.
//!
//! The commit point does not move. A commit's result is never handed back,
//! and so never reaches a client, before the fsync that covers it: inside a
//! group the engine appends and applies without syncing, and readers see
//! nothing until the group's index transaction commits after that fsync.

use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::http::StatusCode;
use parking_lot::{Mutex, MutexGuard};
use tokio::sync::oneshot;

use crate::api_error::{ApiError, ApiResult};
use crate::DaemonEngine;

/// Most commits one batch takes. Bounds how long the first in a batch waits
/// for the others' work under the engine.
const MAX_BATCH: usize = 64;

/// Settles a commit once its group has ended: `None` when the group became
/// durable and visible, otherwise how it failed.
type Settle = Box<dyn FnOnce(Option<&lg_core::Error>) + Send>;

struct Entry {
    /// The commit itself, run under the engine inside the group.
    commit: Box<dyn FnOnce(&mut DaemonEngine) -> Settle + Send>,
    /// Fails the commit if it never settled: the group could not start, or
    /// the commit panicked.
    fail: Box<dyn FnOnce(ApiError) + Send>,
}

#[derive(Default)]
struct Queue {
    entries: VecDeque<Entry>,
    leading: bool,
}

/// Batches concurrent commits behind one journal fsync. See the module docs.
pub struct GroupCommitter {
    engine: Arc<Mutex<DaemonEngine>>,
    queue: Mutex<Queue>,
    batches: AtomicU64,
    commits: AtomicU64,
}

impl GroupCommitter {
    pub fn new(engine: Arc<Mutex<DaemonEngine>>) -> Self {
        GroupCommitter {
            engine,
            queue: Mutex::default(),
            batches: AtomicU64::new(0),
            commits: AtomicU64::new(0),
        }
    }

    fn make_entry<T, F>(commit: F) -> (Entry, oneshot::Receiver<ApiResult<T>>)
    where
        T: Send + 'static,
        F: FnOnce(&mut DaemonEngine) -> ApiResult<T> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        // Share the single sender between the normal settle path and the
        // panic/begin-group failure path via an Option inside a Mutex so
        // exactly one delivery ever happens without cloning results.
        let sender = Arc::new(Mutex::new(Some(tx)));
        let settled = sender.clone();
        let failed = sender;
        let entry = Entry {
            commit: Box::new(move |engine| {
                let result = commit(engine);
                Box::new(move |failure| {
                    if let Some(tx) = settled.lock().take() {
                        let _ = tx.send(settle(result, failure));
                    }
                })
            }),
            fail: Box::new(move |error| {
                if let Some(tx) = failed.lock().take() {
                    let _ = tx.send(Err(error));
                }
            }),
        };
        (entry, rx)
    }

    /// Run `commit` under the engine as part of a group, and return its
    /// result once that group is durable.
    ///
    /// Blocks: call it from a blocking thread, never while holding the engine
    /// lock. When another thread is already leading a batch, this caller waits
    /// directly on its private oneshot channel instead of waking on a shared
    /// condvar (no thundering herd).
    pub fn run<T, F>(self: &Arc<Self>, commit: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut DaemonEngine) -> ApiResult<T> + Send + 'static,
    {
        let (entry, rx) = Self::make_entry(commit);
        let become_leader = {
            let mut queue = self.queue.lock();
            queue.entries.push_back(entry);
            if !queue.leading {
                queue.leading = true;
                true
            } else {
                false
            }
        };

        if become_leader {
            // The first batch holds this commit. Under steady load there is
            // always a next one, and this caller's client is waiting.
            let more = self.run_next_batch();
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) if more => {
                    let this = self.clone();
                    runtime.spawn_blocking(move || this.drain_as_leader());
                }
                _ if more => self.drain_as_leader(),
                _ => {}
            }
        }

        rx.blocking_recv()
            .unwrap_or_else(|_| Err(ApiError::engine_unusable()))
    }

    /// Async entry point: queues `commit` and awaits its per-entry oneshot
    /// without parking a blocking thread when another leader is already active.
    pub async fn run_async<T, F>(self: &Arc<Self>, commit: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut DaemonEngine) -> ApiResult<T> + Send + 'static,
    {
        let (entry, rx) = Self::make_entry(commit);
        let become_leader = {
            let mut queue = self.queue.lock();
            queue.entries.push_back(entry);
            if !queue.leading {
                queue.leading = true;
                true
            } else {
                false
            }
        };

        if become_leader {
            let this = self.clone();
            tokio::task::spawn_blocking(move || this.drain_as_leader());
        }

        rx.await
            .unwrap_or_else(|_| Err(ApiError::engine_unusable()))
    }

    /// Batches run and commits settled so far.
    pub fn stats(&self) -> (u64, u64) {
        (
            self.batches.load(Ordering::Relaxed),
            self.commits.load(Ordering::Relaxed),
        )
    }

    /// Drain queued commits in bounded batches until the queue is empty.
    /// Because the leader drains every batch that arrived while syncing,
    /// followers never need to wake to re-elect a leader.
    fn drain_as_leader(&self) {
        while self.run_next_batch() {}
    }

    /// Run one batch. `false` once the queue is empty, which also ends this
    /// caller's lead; after `true` it has to go on, or let somebody else.
    fn run_next_batch(&self) -> bool {
        let mut queue = self.queue.lock();
        let take = queue.entries.len().min(MAX_BATCH);
        let batch: Vec<Entry> = queue.entries.drain(..take).collect();
        if !batch.is_empty() {
            MutexGuard::unlocked(&mut queue, || self.run_batch(batch));
        }
        queue.leading = !queue.entries.is_empty();
        queue.leading
    }

    fn run_batch(&self, batch: Vec<Entry>) {
        let count = batch.len() as u64;
        let mut settles = Vec::with_capacity(batch.len());
        let ended = {
            let mut engine = self.engine.lock();
            match engine.begin_group() {
                Err(error) => {
                    // Nothing ran, so nothing was journaled.
                    for entry in batch {
                        (entry.fail)(group_error(&error));
                    }
                    return;
                }
                Ok(()) => {
                    for entry in batch {
                        let Entry { commit, fail } = entry;
                        match catch_unwind(AssertUnwindSafe(|| commit(&mut engine))) {
                            Ok(settle) => settles.push(settle),
                            // Whatever it appended is whole and is synced
                            // with the group; it is simply never reported.
                            Err(_) => fail(ApiError::engine_unusable()),
                        }
                    }
                    engine.finish_group()
                }
            }
        };
        let failure = ended.err();
        for settle in settles {
            settle(failure.as_ref());
        }
        self.batches.fetch_add(1, Ordering::Relaxed);
        self.commits.fetch_add(count, Ordering::Relaxed);
    }
}

/// A commit's final result, given how its group ended.
fn settle<T>(result: ApiResult<T>, failure: Option<&lg_core::Error>) -> ApiResult<T> {
    let Some(failure) = failure else {
        return result;
    };
    match result {
        // It journaled, so the group's outcome is its outcome.
        Ok(_) => Err(group_error(failure)),
        // Its record was appended but could not be applied: durable exactly
        // when the group is.
        Err(error) if error.kind == "index_behind" && !is_durable(failure) => {
            Err(group_error(failure))
        }
        // It failed on its own before journaling anything.
        Err(error) => Err(error),
    }
}

/// Whether a group's records reached stable storage despite the failure.
fn is_durable(failure: &lg_core::Error) -> bool {
    matches!(failure, lg_core::Error::IndexBehind { .. })
}

/// One commit's copy of a group failure. Errors are not `Clone`, and each
/// committer needs its own.
fn group_error(error: &lg_core::Error) -> ApiError {
    match error {
        // The fsync passed: every record is history, the index catches up.
        // Reported as committed, through the group's last record.
        lg_core::Error::IndexBehind { .. }
        | lg_core::Error::IndexStale { .. }
        | lg_core::Error::IndexGap { .. }
        | lg_core::Error::JournalUnusable { .. } => ApiError::from(error),
        // Anything else failed the shared sync, which stops the writer.
        _ => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "journal_unusable",
            error.to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_core::durability::PlatformDurability;
    use lg_core::engine::{init, Engine, EngineConfig};

    fn committer() -> (
        tempfile::TempDir,
        Arc<Mutex<DaemonEngine>>,
        Arc<GroupCommitter>,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        init(tmp.path()).unwrap();
        let config = EngineConfig {
            free_bytes_floor: 0,
            free_fraction_floor: 0.0,
            ..EngineConfig::default()
        };
        let (engine, _) = Engine::open(tmp.path(), PlatformDurability, config).unwrap();
        let engine = Arc::new(Mutex::new(engine));
        let committer = Arc::new(GroupCommitter::new(engine.clone()));
        (tmp, engine, committer)
    }

    #[test]
    fn commits_that_queue_behind_a_batch_share_the_next_one() {
        let (_tmp, engine, committer) = committer();
        const WRITERS: usize = 16;

        // Hold the engine so the first committer leads a batch of one and
        // waits on it while every other commit queues.
        let held = engine.lock();
        let handles: Vec<_> = (0..WRITERS)
            .map(|i| {
                let committer = committer.clone();
                std::thread::spawn(move || {
                    committer.run(move |engine| {
                        Ok(engine.put(&format!("obj/{i}"), format!("body {i}").as_bytes())?)
                    })
                })
            })
            .collect();
        while committer.queue.lock().entries.len() < WRITERS - 1 {
            std::thread::yield_now();
        }
        drop(held);

        for handle in handles {
            handle.join().unwrap().unwrap();
        }
        assert_eq!(committer.stats(), (2, WRITERS as u64));
        let engine = engine.lock();
        for i in 0..WRITERS {
            let mut got = Vec::new();
            engine.get(&format!("obj/{i}"), &mut got).unwrap().unwrap();
            assert_eq!(got, format!("body {i}").into_bytes());
        }
        assert!(!engine.in_group());
    }

    #[test]
    fn a_commit_that_fails_alone_does_not_fail_its_group() {
        let (_tmp, engine, committer) = committer();
        let refused: ApiResult<()> =
            committer.run(|_| Err(ApiError::not_found("refused before journaling")));
        assert_eq!(refused.unwrap_err().kind, "not_found");
        committer
            .run(|engine| Ok(engine.put("kept", &b"kept"[..])?))
            .unwrap();
        assert!(engine.lock().head("kept").unwrap().is_some());
    }

    #[test]
    fn a_panicking_commit_is_reported_and_does_not_wedge_the_committer() {
        let (_tmp, engine, committer) = committer();
        let panicked: ApiResult<()> = committer.run(|_| panic!("injected"));
        assert_eq!(panicked.unwrap_err().kind, "engine_unusable");
        committer
            .run(|engine| Ok(engine.put("after", &b"after"[..])?))
            .unwrap();
        assert!(engine.lock().head("after").unwrap().is_some());
    }

    #[test]
    fn a_group_failure_replaces_the_success_of_every_commit_that_journaled() {
        let durable = lg_core::Error::IndexBehind {
            lsn: 7,
            source: Box::new(lg_core::Error::Encode("injected".into())),
        };
        let lost = lg_core::Error::JournalUnusable {
            detail: "injected".into(),
        };
        let journaled = || ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "index_behind", "x");
        let own = ApiError::not_found("x");

        assert_eq!(settle(Ok(()), None).map(|_| "ok").unwrap(), "ok");
        let reported = settle(Ok(()), Some(&durable)).unwrap_err();
        assert_eq!(reported.kind, "index_behind");
        assert_eq!(reported.durable_through_lsn, Some(7));
        assert_eq!(
            settle(Ok(()), Some(&lost)).unwrap_err().kind,
            "journal_unusable"
        );
        // An appended-but-unapplied record is durable exactly when the group is.
        assert_eq!(
            settle::<()>(Err(journaled()), Some(&lost))
                .unwrap_err()
                .kind,
            "journal_unusable"
        );
        assert_eq!(
            settle::<()>(Err(journaled()), Some(&durable))
                .unwrap_err()
                .kind,
            "index_behind"
        );
        // A commit that failed before journaling keeps its own error.
        assert_eq!(
            settle::<()>(Err(own), Some(&lost)).unwrap_err().kind,
            "not_found"
        );
    }
}
