//! Scrubbing: read every payload and prove it still is what it was.
//!
//! On a large library a pass takes hours or days, because it is deliberately
//! slow: it shares the disk with the people using it. Two things follow.
//!
//! It must not stop anything else while it reads. Garbage collection,
//! packing and compaction move and remove files, and holding them off for the
//! length of a pass would mean they never run. So the survey runs with no hold
//! at all and only collects *suspects*: a payload that failed to verify, or a
//! referenced chunk that was not where the index said. Each suspect is then
//! looked at again under a short maintenance hold, where nothing can move.
//! What was merely collected or repacked in the meantime is dropped; what is
//! still wrong is damage.
//!
//! And it will often be interrupted. Each pass starts at a random place, so a
//! machine that is never on for long still gets all of its data read in time.

use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::blob::{BlobStore, LooseEntry, Verification};
use crate::crypto::CryptoSuite;
use crate::durability::{is_media_error, Durability};
use crate::engine::{Layout, MaintenanceHold};
use crate::hash::Blake3;
use crate::journal::{list_segments, replay::verify_closed_segment, ObjectId};
use crate::{index, Error, Result};

/// What a scrub found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrubReport {
    pub blobs_checked: u64,
    pub bytes_checked: u64,
    pub corrupt: Vec<Blake3>,
    pub packed_blobs_checked: u64,
    pub packed_bytes_checked: u64,
    pub packed_corrupt: Vec<Blake3>,
    pub strays: Vec<PathBuf>,
    /// Distinct chunks referenced by a retained manifest (live or in Trash).
    pub referenced_chunks_checked: u64,
    /// Referenced chunks present neither loose nor in an indexed pack. Every
    /// object naming one is known-lost until a peer repairs it.
    pub missing: Vec<Blake3>,
    pub inline_checked: u64,
    /// Inline bodies in the index that no longer match their manifest hash.
    /// The journal holds the authoritative copy; rebuilding the index
    /// restores them.
    pub inline_corrupt: Vec<(ObjectId, u64)>,
    /// Encrypted inline bodies that could not be checked without the key.
    pub inline_unverified: u64,
    /// Closed journal segments read to their end.
    #[serde(default)]
    pub journal_segments_checked: u64,
    /// Closed segments with an unreadable record. The node keeps running on
    /// its index, but cannot rebuild it, and will refuse a start that has to
    /// read past the damage: take a backup of the files now.
    #[serde(default)]
    pub journal_damage: Vec<PathBuf>,
}

impl ScrubReport {
    pub fn is_clean(&self) -> bool {
        self.corrupt.is_empty()
            && self.packed_corrupt.is_empty()
            && self.strays.is_empty()
            && self.missing.is_empty()
            && self.inline_corrupt.is_empty()
            && self.journal_damage.is_empty()
    }
}

/// How fast a scrub may read, and how to stop it.
#[derive(Debug, Clone, Default)]
pub struct Pace {
    bytes_per_second: Option<u64>,
    stop: Arc<AtomicBool>,
    next_read: Option<Instant>,
}

impl Pace {
    /// As fast as the disk allows, and never stopped.
    pub fn unlimited() -> Self {
        Self::default()
    }

    /// At most `bytes_per_second` on average, `None` for no limit, until
    /// `stop` is set.
    pub fn new(bytes_per_second: Option<u64>, stop: Arc<AtomicBool>) -> Self {
        Pace {
            bytes_per_second: bytes_per_second.filter(|rate| *rate > 0),
            stop,
            next_read: None,
        }
    }

    /// Account for `bytes` just read and wait until the next read is due.
    fn spend(&mut self, bytes: u64) -> Result<()> {
        /// How long a stop request may go unnoticed.
        const SLICE: Duration = Duration::from_millis(100);
        if let Some(rate) = self.bytes_per_second {
            let now = Instant::now();
            // Time not used is not saved up: a slow stretch must not be
            // followed by a burst.
            let due = self.next_read.map_or(now, |due| due.max(now))
                + Duration::from_secs_f64(bytes as f64 / rate as f64);
            self.next_read = Some(due);
            while !self.stop.load(Ordering::Relaxed) {
                let left = due.saturating_duration_since(Instant::now());
                // Small debts are carried over rather than slept off, or a
                // pack of tiny entries would cost a timer for each of them.
                if left < Duration::from_millis(5) {
                    break;
                }
                std::thread::sleep(left.min(SLICE));
            }
        }
        if self.stop.load(Ordering::Relaxed) {
            return Err(Error::ScrubStopped);
        }
        Ok(())
    }
}

/// What a survey read, and what it has to look at again.
#[derive(Debug, Default)]
pub(crate) struct Survey {
    report: ScrubReport,
    loose: Vec<Blake3>,
    packed: Vec<Blake3>,
    missing: Vec<Blake3>,
    strays: Vec<PathBuf>,
    segments: Vec<PathBuf>,
}

/// A scrub detached from the engine. See [`crate::engine::Engine::scrubber`].
pub struct Scrubber<D: Durability> {
    blobs: Arc<BlobStore<D>>,
    index_path: PathBuf,
    packs_dir: PathBuf,
    journal_dir: PathBuf,
    crypto: Option<CryptoSuite>,
}

impl<D: Durability> Scrubber<D> {
    pub(crate) fn new(
        blobs: Arc<BlobStore<D>>,
        layout: &Layout,
        crypto: Option<CryptoSuite>,
    ) -> Self {
        Scrubber {
            blobs,
            index_path: layout.index(),
            packs_dir: layout.packs(),
            journal_dir: layout.journal(),
            crypto,
        }
    }

    /// Read everything at `pace`, then confirm what looked wrong.
    ///
    /// Nothing is locked or held off during the long part. `hold` is called
    /// once at the end, to keep maintenance from moving files while the
    /// suspects are checked again; take it through the engine
    /// ([`hold_maintenance`]), so that no maintenance is still running.
    ///
    /// A report is never wrong about damage or loss: a referenced chunk is
    /// always durable before its manifest commits. It may miss what was
    /// written after the pass went by.
    ///
    /// [`hold_maintenance`]: crate::engine::Engine::hold_maintenance
    pub fn run(
        &self,
        mut pace: Pace,
        hold: impl FnOnce() -> MaintenanceHold,
    ) -> Result<ScrubReport> {
        let reader = index::IndexReader::open(&self.index_path)?;
        let survey = self.survey(reader.connection(), &mut pace)?;
        let _hold = hold();
        self.confirm(reader.connection(), survey)
    }

    pub(crate) fn survey(&self, conn: &rusqlite::Connection, pace: &mut Pace) -> Result<Survey> {
        let mut survey = Survey::default();
        // First, because it is small and losing it costs the most.
        self.survey_journal(&mut survey, pace)?;
        let start = self.random_start();
        // Half of all passes begin with the packs, so that neither part is
        // always the one an interruption cuts off.
        if start & 1 == 0 {
            self.survey_loose(start, &mut survey, pace)?;
            self.survey_packs(conn, start, &mut survey, pace)?;
        } else {
            self.survey_packs(conn, start, &mut survey, pace)?;
            self.survey_loose(start, &mut survey, pace)?;
        }
        self.survey_inline(conn, &mut survey, pace)?;
        self.survey_references(conn, &mut survey)?;
        Ok(survey)
    }

    fn random_start(&self) -> u8 {
        let mut start = [0u8];
        // Any start is a correct one; a fixed one only spreads less evenly.
        let _ = getrandom::fill(&mut start);
        start[0]
    }

    /// Verify every closed journal segment. The newest one is still being
    /// appended to, so a short read at its end would mean nothing.
    fn survey_journal(&self, survey: &mut Survey, pace: &mut Pace) -> Result<()> {
        let mut segments = list_segments(&self.journal_dir)?;
        segments.pop();
        for segment in segments {
            match segment_is_damaged(&segment.path) {
                Ok((bytes, damaged)) => {
                    survey.report.journal_segments_checked += 1;
                    if damaged {
                        survey.segments.push(segment.path);
                    }
                    pace.spend(bytes)?;
                }
                // Compacted since the directory was listed.
                Err(error) if is_absent(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Verify the loose fan-out, one directory at a time.
    fn survey_loose(&self, start: u8, survey: &mut Survey, pace: &mut Pace) -> Result<()> {
        let mut buffer = vec![0u8; 64 * 1024];
        self.blobs.walk_from(start, |entry| {
            let (hash, path, len) = match entry {
                LooseEntry::Blob {
                    hash, path, len, ..
                } => (hash, path, len),
                LooseEntry::Stray(path) => {
                    survey.strays.push(path);
                    return Ok(());
                }
            };
            match self.blobs.verify_path_with_buf(&path, &hash, &mut buffer) {
                Ok(Verification::Ok { .. }) => {}
                // Collected or packed since the directory was listed.
                Ok(Verification::Missing) => return Ok(()),
                Ok(Verification::Corrupt { .. }) => survey.loose.push(hash),
                Err(error) if is_unreadable(&error) => survey.loose.push(hash),
                Err(error) => return Err(error),
            }
            survey.report.blobs_checked += 1;
            survey.report.bytes_checked += len;
            pace.spend(len)
        })
    }

    fn survey_packs(
        &self,
        conn: &rusqlite::Connection,
        start: u8,
        survey: &mut Survey,
        pace: &mut Pace,
    ) -> Result<()> {
        let mut pack_ids = index::list_pack_ids_in(conn)?;
        if !pack_ids.is_empty() {
            let first = usize::from(start) * pack_ids.len() / 256;
            pack_ids.rotate_left(first);
        }
        for pack_id in pack_ids {
            let path = self.pack_path(&pack_id);
            let file = File::open(&path).ok();
            for (hash, offset, len) in index::pack_entries_for_pack_in(conn, &pack_id)? {
                let intact = file.as_ref().is_some_and(|file| {
                    crate::pack::read_pack_blob_from_file(file, &path, offset, len, &hash).is_ok()
                });
                if !intact {
                    survey.packed.push(hash);
                }
                survey.report.packed_blobs_checked += 1;
                survey.report.packed_bytes_checked += u64::from(len);
                pace.spend(u64::from(len))?;
            }
        }
        Ok(())
    }

    /// Inline bodies live in the index itself and never move, so a mismatch
    /// needs no second look.
    fn survey_inline(
        &self,
        conn: &rusqlite::Connection,
        survey: &mut Survey,
        pace: &mut Pace,
    ) -> Result<()> {
        let report = &mut survey.report;
        index::inline_bodies_in(
            conn,
            &mut |object_id, version, content_hash, scheme, body| {
                let plain = match (scheme, &self.crypto) {
                    (0, _) => Some(std::borrow::Cow::Borrowed(body)),
                    (_, Some(crypto)) => crypto
                        .decrypt_inline(body)
                        .ok()
                        .map(std::borrow::Cow::Owned),
                    (_, None) => {
                        report.inline_unverified += 1;
                        return Ok(());
                    }
                };
                report.inline_checked += 1;
                if plain.is_none_or(|plain| Blake3::of(&plain) != content_hash) {
                    report.inline_corrupt.push((object_id, version));
                }
                pace.spend(body.len() as u64)
            },
        )
    }

    /// Existing files verifying is half the invariant. The other half is that
    /// every chunk a retained manifest names is there at all.
    fn survey_references(&self, conn: &rusqlite::Connection, survey: &mut Survey) -> Result<()> {
        // Listed first and looked up after, so that a store with many chunks
        // does not pin one read transaction while the disk is asked for each.
        let mut referenced = Vec::new();
        index::referenced_chunks_in(conn, &mut |hash| {
            referenced.push(hash);
            Ok(())
        })?;
        survey.report.referenced_chunks_checked = referenced.len() as u64;
        for hash in referenced {
            if !self.is_present(conn, &hash)? {
                survey.missing.push(hash);
            }
        }
        Ok(())
    }

    /// Look at every suspect again. Maintenance must be held off.
    pub(crate) fn confirm(
        &self,
        conn: &rusqlite::Connection,
        survey: Survey,
    ) -> Result<ScrubReport> {
        let Survey {
            mut report,
            loose,
            packed,
            missing,
            strays,
            segments,
        } = survey;
        for path in segments {
            match segment_is_damaged(&path) {
                Ok((_, true)) => report.journal_damage.push(path),
                Ok((_, false)) => {}
                Err(error) if is_absent(&error) => {}
                Err(error) => return Err(error),
            }
        }
        for hash in loose {
            match self.blobs.verify(&hash) {
                Ok(Verification::Corrupt { .. }) => report.corrupt.push(hash),
                Ok(Verification::Ok { .. } | Verification::Missing) => {}
                Err(error) if is_unreadable(&error) => report.corrupt.push(hash),
                Err(error) => return Err(error),
            }
        }
        for hash in packed {
            let Some(entry) = index::pack_entry_in(conn, &hash)? else {
                continue;
            };
            let read = crate::pack::read_pack_blob(
                &self.packs_dir,
                &entry.pack_id,
                entry.offset,
                entry.len,
                &hash,
            );
            if read.is_err() {
                report.packed_corrupt.push(hash);
            }
        }
        let mut lost = HashSet::new();
        for hash in missing {
            if index::is_referenced_in(conn, &hash)?
                && !self.is_present(conn, &hash)?
                && lost.insert(hash)
            {
                report.missing.push(hash);
            }
        }
        report.strays = strays.into_iter().filter(|path| path.exists()).collect();
        // A pass can begin anywhere; its report should not depend on where.
        report.corrupt.sort_unstable();
        report.packed_corrupt.sort_unstable();
        report.missing.sort_unstable();
        report.strays.sort_unstable();
        Ok(report)
    }

    fn is_present(&self, conn: &rusqlite::Connection, hash: &Blake3) -> Result<bool> {
        Ok(self.blobs.contains(hash) || index::pack_entry_in(conn, hash)?.is_some())
    }

    fn pack_path(&self, pack_id: &str) -> PathBuf {
        Path::new(&self.packs_dir).join(format!("{pack_id}.pack"))
    }
}

/// The size of a closed segment and whether any of it can no longer be read.
fn segment_is_damaged(path: &Path) -> Result<(u64, bool)> {
    match verify_closed_segment(path) {
        Ok((bytes, damage)) => Ok((bytes, damage.is_some())),
        Err(error) if is_unreadable(&error) => Ok((0, true)),
        Err(error) => Err(error),
    }
}

fn is_absent(error: &Error) -> bool {
    matches!(error, Error::Io { source, .. } if source.kind() == std::io::ErrorKind::NotFound)
}

/// A sector the disk can no longer read is damage to report, not a reason to
/// leave the rest of the store unread.
fn is_unreadable(error: &Error) -> bool {
    matches!(error, Error::Io { source, .. } if is_media_error(source))
}
