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
use crate::journal::replay::{self, ReplayOutcome};
use crate::journal::segment::{self, SegmentHeader, SEGMENT_HEADER_LEN};
use crate::{Error, Lsn, NodeId, Result};

#[derive(Debug, Clone)]
pub struct JournalConfig {
    pub max_segment_bytes: u64,
    pub roll_interval: Duration,
}

impl Default for JournalConfig {
    fn default() -> Self {
        JournalConfig {
            max_segment_bytes: 64 * 1024 * 1024,
            roll_interval: Duration::from_secs(60 * 60),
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
        Self::open_with(dir, node_id, durability, config, Lsn::MAX, |_, _, _, _| {
            Ok(())
        })
    }

    /// Recover the journal, handing every record at or above `from_lsn` to
    /// `visit`, then open the tail for appending.
    ///
    /// Recovery and materialization are one pass on purpose: the index cursor
    /// and the writer position come from the same scan, so they cannot drift.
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
        std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;

        let outcome = replay::replay(dir, node_id, from_lsn, visit)?;
        if let Some(truncation) = &outcome.truncation {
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
        };

        Ok((writer, outcome))
    }

    /// Write a framed record. Does **not** make it durable.
    pub fn append(&mut self, kind: u8, flags: u8, payload: &[u8]) -> Result<Lsn> {
        if payload.len() > frame::MAX_RECORD_LEN {
            return Err(Error::RecordTooLarge {
                len: payload.len(),
                max: frame::MAX_RECORD_LEN,
            });
        }

        let needed = frame::frame_len(payload.len()) as u64;
        if self.should_roll(needed) {
            self.roll()?;
        }

        crate::failpoint!("journal.before_append");

        self.scratch.clear();
        frame::encode_into(&mut self.scratch, kind, flags, payload)?;
        self.file
            .write_all(&self.scratch)
            .map_err(|e| Error::io(&self.path, e))?;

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
    pub fn sync(&mut self) -> Result<()> {
        if self.unsynced == 0 {
            return Ok(());
        }
        self.durability
            .sync_file(&self.file)
            .map_err(|e| Error::io(&self.path, e))?;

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
        if self.segment_bytes > SEGMENT_HEADER_LEN as u64 {
            self.roll()?;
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
