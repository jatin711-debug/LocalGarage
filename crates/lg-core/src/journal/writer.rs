//! The journal writer.
//!
//! Append and sync are deliberately separate operations. That separation is what
//! lets the commit engine batch several concurrent uploads behind a single
//! fsync, which is the difference between tens and thousands of small writes per
//! second. It also means every caller has to be explicit about where the commit
//! point is, which is exactly the property we want to be hard to get wrong.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::durability::Durability;
use crate::journal::frame;
use crate::journal::record::Record;
use crate::journal::replay::{self, ReplayOutcome, ReplayPolicy};
use crate::journal::segment::{self, SegmentHeader, SEGMENT_HEADER_LEN};
use crate::{Error, Lsn, NodeId, Result};

#[derive(Debug, Clone)]
pub struct JournalConfig {
    pub max_segment_bytes: u64,
    pub roll_interval: Duration,
    /// What recovery may do with damage before the tail segment. Anything
    /// other than [`ReplayPolicy::Strict`] can discard acknowledged history and
    /// is reserved for explicit operator salvage.
    pub replay_policy: ReplayPolicy,
}

impl Default for JournalConfig {
    fn default() -> Self {
        JournalConfig {
            max_segment_bytes: 64 * 1024 * 1024,
            roll_interval: Duration::from_secs(60 * 60),
            replay_policy: ReplayPolicy::Strict,
        }
    }
}

pub struct JournalWriter<D: Durability> {
    dir: PathBuf,
    node_id: NodeId,
    durability: D,
    config: JournalConfig,
    file: File,
    path: PathBuf,
    segment_bytes: u64,
    segment_opened: Instant,
    next_lsn: Lsn,
    unsynced: usize,
    scratch: Vec<u8>,
    /// Set by the first append, sync, or roll that fails. After that the
    /// on-disk tail is unknown: a short write may have left a partial frame,
    /// and after a failed fsync the kernel may have dropped dirty pages while
    /// reporting a later fsync as successful. Any further append would land
    /// behind bytes that recovery truncates, so the writer refuses all work
    /// until the journal is reopened and replay repairs the tail.
    failed: Option<String>,
}

impl<D: Durability> JournalWriter<D> {
    /// Recover the journal and open its tail for appending, without visiting
    /// any records.
    pub fn open(
        dir: &Path,
        node_id: NodeId,
        durability: D,
        config: JournalConfig,
    ) -> Result<(Self, ReplayOutcome)> {
        Self::recover(
            dir,
            node_id,
            durability,
            config,
            Lsn::MAX,
            None,
            |_, _, _, _| Ok(()),
        )
    }

    /// Recover the journal, handing every record at or above `from_lsn` to
    /// `visit`, then open the tail for appending.
    ///
    /// Recovery and materialization are one pass on purpose: the index cursor
    /// and the writer position come from the same scan, so they cannot drift.
    ///
    /// `from_lsn` also says what is known to be durable: the index applies a
    /// record only after its sync, so every record below `from_lsn` was
    /// acknowledged. A tail damaged below it is refused with
    /// [`JournalIntegrity::DamagedTail`] and left untouched, unless the policy
    /// is an explicit salvage.
    pub fn open_with<F>(
        dir: &Path,
        node_id: NodeId,
        durability: D,
        config: JournalConfig,
        from_lsn: Lsn,
        visit: F,
    ) -> Result<(Self, ReplayOutcome)>
    where
        F: FnMut(Lsn, u8, u8, &[u8]) -> Result<()>,
    {
        Self::recover(
            dir,
            node_id,
            durability,
            config,
            from_lsn,
            Some(from_lsn),
            visit,
        )
    }

    fn recover<F>(
        dir: &Path,
        node_id: NodeId,
        durability: D,
        config: JournalConfig,
        from_lsn: Lsn,
        index_next: Option<Lsn>,
        visit: F,
    ) -> Result<(Self, ReplayOutcome)>
    where
        F: FnMut(Lsn, u8, u8, &[u8]) -> Result<()>,
    {
        std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;

        // A process that died may have left records it never flushed. They read
        // back like any other, and would be applied to the index, yet a power
        // cut could still take them away. Flush them before building on them.
        if let Some(tail) = replay::list_segments(dir)?.last() {
            OpenOptions::new()
                .append(true)
                .open(&tail.path)
                .and_then(|file| durability.sync_file(&file))
                .map_err(|e| Error::io(&tail.path, e))?;
            durability.sync_dir(dir).map_err(|e| Error::io(dir, e))?;
        }

        let mut outcome = replay::replay_with(dir, node_id, from_lsn, config.replay_policy, visit)?;
        if let Some(truncation) = &outcome.truncation {
            if let (ReplayPolicy::Strict, Some(index_next)) = (config.replay_policy, index_next) {
                truncation.refuse_below(index_next)?;
            }
            outcome.set_aside =
                replay::apply_truncation(dir, truncation, &outcome.superseded, &durability)?;
        }

        // Re-list after truncation: a segment whose header never landed has been
        // set aside by now, so the tail may have moved.
        let segments = replay::list_segments(dir)?;
        let (path, file, segment_bytes) = match segments.last() {
            Some(info) => {
                let file = OpenOptions::new()
                    .read(true)
                    .append(true)
                    .open(&info.path)
                    .map_err(|e| Error::io(&info.path, e))?;
                let len = file.metadata().map_err(|e| Error::io(&info.path, e))?.len();
                (info.path.clone(), file, len)
            }
            None => create_segment(dir, node_id, outcome.next_lsn, &durability)?,
        };

        let writer = JournalWriter {
            dir: dir.to_path_buf(),
            node_id,
            durability,
            config,
            file,
            path,
            segment_bytes,
            segment_opened: Instant::now(),
            next_lsn: outcome.next_lsn,
            unsynced: 0,
            scratch: Vec::new(),
            failed: None,
        };

        Ok((writer, outcome))
    }

    /// Refuse work once an I/O failure has made the tail position unknown.
    /// Refuse with `JournalUnusable` once an I/O failure has stopped the writer.
    pub fn ensure_usable(&self) -> Result<()> {
        match &self.failed {
            Some(detail) => Err(Error::JournalUnusable {
                detail: detail.clone(),
            }),
            None => Ok(()),
        }
    }

    /// Record a failure that leaves the on-disk tail in an unknown state.
    fn fail(&mut self, error: Error) -> Error {
        if self.failed.is_none() {
            self.failed = Some(error.to_string());
        }
        error
    }

    /// Whether an earlier I/O failure has made this writer refuse all work.
    pub fn is_failed(&self) -> bool {
        self.failed.is_some()
    }

    /// Write a framed record. Does **not** make it durable.
    ///
    /// Any I/O failure here, including one while rolling to a new segment,
    /// leaves the writer refusing all further work until it is reopened.
    pub fn append(&mut self, kind: u8, flags: u8, payload: &[u8]) -> Result<Lsn> {
        self.ensure_usable()?;
        if payload.len() > frame::MAX_RECORD_LEN {
            return Err(Error::RecordTooLarge {
                len: payload.len(),
                max: frame::MAX_RECORD_LEN,
            });
        }

        let needed = frame::frame_len(payload.len()) as u64;
        if self.should_roll(needed) {
            if let Err(e) = self.roll() {
                return Err(self.fail(e));
            }
        }

        crate::failpoint!("journal.before_append");

        self.scratch.clear();
        frame::encode_into(&mut self.scratch, kind, flags, payload)?;
        if let Err(e) = self.file.write_all(&self.scratch) {
            let error = Error::io(&self.path, e);
            return Err(self.fail(error));
        }

        crate::failpoint!("journal.after_append");

        self.segment_bytes += needed;
        self.unsynced += 1;
        let lsn = self.next_lsn;
        self.next_lsn += 1;
        Ok(lsn)
    }

    /// Encode and append a typed record. Still not durable.
    pub fn append_record(&mut self, record: &Record) -> Result<Lsn> {
        let payload = record.encode()?;
        self.append(record.kind(), 0, &payload)
    }

    /// Encode and append several records. Still not durable.
    ///
    /// Every record is encoded and checked against the frame limit before the
    /// first byte is written, so a record this writer would refuse cannot leave
    /// the ones before it in the file. Unsynced frames that reach the disk
    /// become history on the next sync or reopen whatever the caller was told,
    /// so a batch must be written whole or not at all.
    pub fn append_all(&mut self, records: &[Record]) -> Result<Vec<Lsn>> {
        let mut encoded = Vec::with_capacity(records.len());
        for record in records {
            let payload = record.encode()?;
            if payload.len() > frame::MAX_RECORD_LEN {
                return Err(Error::RecordTooLarge {
                    len: payload.len(),
                    max: frame::MAX_RECORD_LEN,
                });
            }
            encoded.push((record.kind(), payload));
        }
        let mut lsns = Vec::with_capacity(encoded.len());
        for (kind, payload) in &encoded {
            lsns.push(self.append(*kind, 0, payload)?);
        }
        Ok(lsns)
    }

    /// Append a replicated record with an explicit expected LSN.
    ///
    /// Enforces 1:1 primary-to-follower LSN continuity. Returns `Error::LsnGap`
    /// if the replicated record does not strictly match `self.next_lsn`.
    pub fn append_replicated_record(&mut self, expected_lsn: Lsn, record: &Record) -> Result<Lsn> {
        if expected_lsn != self.next_lsn {
            return Err(Error::LsnGap {
                expected: self.next_lsn,
                got: expected_lsn,
            });
        }
        self.append_record(record)
    }

    /// Force everything appended so far to stable storage.
    ///
    /// This is the commit point. Nothing before this call may be acknowledged to
    /// a client.
    ///
    /// A failed sync is never retried: after one, the kernel may already have
    /// discarded the dirty pages, and a later sync could report success for
    /// data that is gone. The writer refuses all work until it is reopened.
    pub fn sync(&mut self) -> Result<()> {
        self.ensure_usable()?;
        if self.unsynced == 0 {
            return Ok(());
        }
        if let Err(e) = self.durability.sync_file(&self.file) {
            let error = Error::io(&self.path, e);
            return Err(self.fail(error));
        }

        // The commit point has just passed: everything appended is durable.
        crate::failpoint!("journal.after_sync");

        self.unsynced = 0;
        Ok(())
    }

    /// Append one record and make it durable.
    ///
    /// Convenience for callers with nothing to batch. Throughput-sensitive
    /// paths should append many and sync once.
    pub fn commit(&mut self, record: &Record) -> Result<Lsn> {
        let lsn = self.append_record(record)?;
        self.sync()?;
        Ok(lsn)
    }

    pub fn next_lsn(&self) -> Lsn {
        self.next_lsn
    }

    /// Records written but not yet forced to stable storage.
    pub fn unsynced(&self) -> usize {
        self.unsynced
    }

    /// LSN after the last record known to be on stable storage.
    pub fn durable_next_lsn(&self) -> Lsn {
        self.next_lsn - self.unsynced as Lsn
    }

    pub fn current_segment(&self) -> &Path {
        &self.path
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn current_segment_path(&self) -> &Path {
        &self.path
    }

    pub fn force_roll(&mut self) -> Result<()> {
        self.ensure_usable()?;
        if self.segment_bytes > SEGMENT_HEADER_LEN as u64 {
            if let Err(e) = self.roll() {
                return Err(self.fail(e));
            }
        }
        Ok(())
    }

    fn should_roll(&self, needed: u64) -> bool {
        // Never roll an empty segment: that would leave a header-only file
        // behind for every oversized record.
        let has_records = self.segment_bytes > SEGMENT_HEADER_LEN as u64;
        has_records
            && (self.segment_bytes + needed > self.config.max_segment_bytes
                || self.segment_opened.elapsed() >= self.config.roll_interval)
    }

    fn roll(&mut self) -> Result<()> {
        // Sync before rolling. Otherwise a later segment could exist on disk
        // while records in the earlier one are still only in the page cache,
        // and recovery would see a gap it cannot explain.
        self.sync()?;

        let (path, file, segment_bytes) =
            create_segment(&self.dir, self.node_id, self.next_lsn, &self.durability)?;
        self.path = path;
        self.file = file;
        self.segment_bytes = segment_bytes;
        self.segment_opened = Instant::now();

        crate::failpoint!("journal.after_roll");
        Ok(())
    }
}

fn create_segment<D: Durability>(
    dir: &Path,
    node_id: NodeId,
    first_lsn: Lsn,
    durability: &D,
) -> Result<(PathBuf, File, u64)> {
    let path = dir.join(segment::segment_file_name(first_lsn));
    let mut file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .append(true)
        .open(&path)
        .map_err(|e| Error::io(&path, e))?;

    let header = SegmentHeader::new(node_id, first_lsn, now_unix_ms());
    file.write_all(&header.encode())
        .map_err(|e| Error::io(&path, e))?;
    durability
        .sync_file(&file)
        .map_err(|e| Error::io(&path, e))?;
    durability.sync_dir(dir).map_err(|e| Error::io(dir, e))?;

    Ok((path, file, SEGMENT_HEADER_LEN as u64))
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
