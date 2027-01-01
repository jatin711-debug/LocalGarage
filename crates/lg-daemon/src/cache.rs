//! Bounded, process-local caches for derived daemon work.
//!
//! The cache is deliberately not part of the storage authority. Every value is
//! reproducible from the journal, blobs, or a fresh diagnostic scan. A restart
//! may discard all entries without changing what the node owns or serves.

use std::sync::Arc;
use std::time::Duration;

use moka::sync::Cache;

use crate::diagnostics::DiagnosticSnapshot;
use crate::metrics::Metrics;

const THUMBNAIL_CACHE_BYTES: u64 = 32 * 1024 * 1024;
const THUMBNAIL_TTI: Duration = Duration::from_secs(10 * 60);
const DIAGNOSTICS_TTL: Duration = Duration::from_secs(5);

/// Identifies one deterministic thumbnail transform.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct ThumbnailKey {
    pub content_hash: String,
    pub width: u16,
    pub height: u16,
    pub format_version: u8,
}

/// The small set of failure classes that are safe to share with concurrent
/// thumbnail callers. The original engine error remains the authority for the
/// leader request; this class keeps waiters from turning corruption into a
/// successful response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbnailFailureKind {
    Missing,
    Corrupt,
    /// The object is intact, but no thumbnail can be made of it.
    Unsupported,
    Internal,
}

/// A thumbnail generation failure held briefly by Moka's single-flight path.
#[derive(Debug, Clone)]
pub struct ThumbnailFailure {
    pub kind: ThumbnailFailureKind,
    pub message: String,
}

impl ThumbnailFailure {
    pub fn new(kind: ThumbnailFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn weight(&self) -> u32 {
        self.message.len().saturating_add(1).min(u32::MAX as usize) as u32
    }
}

struct ThumbnailEntry {
    result: Result<Arc<[u8]>, ThumbnailFailure>,
}

impl ThumbnailEntry {
    fn success(bytes: Arc<[u8]>) -> Self {
        Self { result: Ok(bytes) }
    }

    fn failure(error: ThumbnailFailure) -> Self {
        Self { result: Err(error) }
    }

    fn weight(&self) -> u32 {
        match &self.result {
            Ok(bytes) => bytes.len().min(u32::MAX as usize) as u32,
            Err(error) => error.weight(),
        }
        .max(1)
    }
}

/// Process-local derived-state cache manager.
pub struct CacheManager {
    thumbnails: Cache<ThumbnailKey, Arc<ThumbnailEntry>>,
    diagnostics: Cache<(), Arc<DiagnosticSnapshot>>,
    /// Most recent completed scrub, reused by fast diagnostics polls.
    last_scrub: parking_lot::Mutex<Option<crate::scrub::CompletedScrub>>,
    /// Held for the length of a full diagnostic scan, so scans never stack.
    diagnostics_scan: parking_lot::Mutex<()>,
    /// Bumped each time a scan stores its snapshot.
    diagnostics_generation: std::sync::atomic::AtomicU64,
    metrics: Arc<Metrics>,
}

impl CacheManager {
    pub fn new(metrics: Arc<Metrics>) -> Self {
        let thumbnails = Cache::builder()
            .max_capacity(THUMBNAIL_CACHE_BYTES)
            .weigher(|_key: &ThumbnailKey, value: &Arc<ThumbnailEntry>| value.weight())
            .time_to_idle(THUMBNAIL_TTI)
            .build();
        let diagnostics = Cache::builder()
            .max_capacity(1)
            .time_to_live(DIAGNOSTICS_TTL)
            .build();

        Self {
            thumbnails,
            diagnostics,
            last_scrub: parking_lot::Mutex::new(None),
            diagnostics_scan: parking_lot::Mutex::new(()),
            diagnostics_generation: std::sync::atomic::AtomicU64::new(0),
            metrics,
        }
    }

    /// Load a thumbnail once for concurrent callers and retain successful
    /// bytes subject to the weighted memory cap. Failures are removed
    /// immediately so a transient corrupt/missing source is never cached as a
    /// durable fact.
    pub fn get_or_generate_thumbnail<F>(
        &self,
        key: ThumbnailKey,
        generate: F,
    ) -> Result<Arc<[u8]>, ThumbnailFailure>
    where
        F: FnOnce() -> Result<Arc<[u8]>, ThumbnailFailure>,
    {
        if let Some(entry) = self.thumbnails.get(&key) {
            Metrics::incr(&self.metrics.thumbnail_cache_hits, 1);
            return entry.result.clone();
        }

        Metrics::incr(&self.metrics.thumbnail_cache_misses, 1);
        let entry = self.thumbnails.get_with(key.clone(), || match generate() {
            Ok(bytes) => Arc::new(ThumbnailEntry::success(bytes)),
            Err(error) => Arc::new(ThumbnailEntry::failure(error)),
        });

        let result = entry.result.clone();
        if result.is_err() {
            self.thumbnails.invalidate(&key);
        }
        result
    }

    /// Cache a verified thumbnail read from the derived on-disk cache.
    pub fn insert_thumbnail(&self, key: ThumbnailKey, bytes: Arc<[u8]>) {
        self.thumbnails
            .insert(key, Arc::new(ThumbnailEntry::success(bytes)));
    }

    pub fn invalidate_thumbnail(&self, key: &ThumbnailKey) {
        self.thumbnails.invalidate(key);
    }

    /// Synchronize Moka thumbnail entry/byte gauges on metrics scrape rather
    /// than forcing synchronous maintenance on every thumbnail request.
    pub fn sync_thumbnail_metrics(&self) {
        self.thumbnails.run_pending_tasks();
        self.metrics.thumbnail_cache_entries.store(
            self.thumbnails.entry_count(),
            std::sync::atomic::Ordering::Relaxed,
        );
        self.metrics.thumbnail_cache_bytes.store(
            self.thumbnails.weighted_size(),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub fn last_scrub(&self) -> Option<crate::scrub::CompletedScrub> {
        self.last_scrub.lock().clone()
    }

    pub fn store_last_scrub(&self, completed: crate::scrub::CompletedScrub) {
        *self.last_scrub.lock() = Some(completed);
    }

    pub fn diagnostics(&self) -> Option<Arc<DiagnosticSnapshot>> {
        match self.diagnostics.get(&()) {
            Some(snapshot) => {
                Metrics::incr(&self.metrics.diagnostics_cache_hits, 1);
                Some(snapshot)
            }
            None => {
                Metrics::incr(&self.metrics.diagnostics_cache_misses, 1);
                None
            }
        }
    }

    pub fn store_diagnostics(&self, snapshot: Arc<DiagnosticSnapshot>) {
        self.diagnostics.insert((), snapshot);
        self.diagnostics_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// Wait for the right to run a full diagnostic scan; only one runs at a
    /// time. Also reports whether another scan stored a snapshot while this
    /// caller waited: that snapshot started no earlier than this call, so it
    /// is as fresh as a new scan would be.
    pub fn begin_diagnostics_scan(&self) -> (parking_lot::MutexGuard<'_, ()>, bool) {
        use std::sync::atomic::Ordering;
        let seen = self.diagnostics_generation.load(Ordering::Acquire);
        let scan = self.diagnostics_scan.lock();
        let finished_meanwhile = self.diagnostics_generation.load(Ordering::Acquire) != seen;
        (scan, finished_meanwhile)
    }

    pub fn invalidate_diagnostics(&self) {
        self.diagnostics.invalidate(&());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn key(value: &str) -> ThumbnailKey {
        ThumbnailKey {
            content_hash: value.to_string(),
            width: 320,
            height: 320,
            format_version: 1,
        }
    }

    #[test]
    fn successful_thumbnail_is_reused() {
        let metrics = Arc::new(Metrics::default());
        let cache = CacheManager::new(metrics.clone());
        let calls = AtomicU64::new(0);

        let first = cache
            .get_or_generate_thumbnail(key("a"), || {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok(Arc::<[u8]>::from(vec![1_u8, 2, 3]))
            })
            .expect("thumbnail generation should succeed");
        let second = cache
            .get_or_generate_thumbnail(key("a"), || {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok(Arc::<[u8]>::from(vec![9_u8]))
            })
            .expect("cached thumbnail should succeed");

        assert_eq!(first.as_ref(), &[1, 2, 3]);
        assert_eq!(second.as_ref(), &[1, 2, 3]);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.thumbnail_cache_hits.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.thumbnail_cache_misses.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn failed_thumbnail_is_not_retained() {
        let cache = CacheManager::new(Arc::new(Metrics::default()));
        let first = cache.get_or_generate_thumbnail(key("bad"), || {
            Err(ThumbnailFailure::new(
                ThumbnailFailureKind::Corrupt,
                "corrupt thumbnail",
            ))
        });
        assert!(first.is_err());

        let second =
            cache.get_or_generate_thumbnail(key("bad"), || Ok(Arc::<[u8]>::from(vec![7_u8])));
        assert_eq!(
            second.expect("retry should run after failure").as_ref(),
            &[7]
        );
    }
}
