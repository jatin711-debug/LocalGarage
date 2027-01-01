//! Journal replay.
//!
//! Three rules here matter more than they look, and all three exist because a
//! journal is read after a crash, not during one:
//!
//! 1. Stop at the first bad frame and never scan past it. Some devices retire
//!    sectors out of order, so a valid-looking record can sit beyond a torn one.
//!    Reading it would resurrect state that was never acknowledged.
//! 2. Truncate on disk, not just in memory, or the next append writes past the
//!    garbage and permanently embeds it.
//! 3. The caller applies records and advances its cursor in one transaction,
//!    which is what lets this run on every boot instead of only after a crash.
//!
//! Automatic repair is confined to the **tail** segment. The writer syncs a
//! segment before it creates the next one, so a closed segment can never hold
//! an unsynced, torn tail: damage there is media corruption or tampering, and
//! everything after it was acknowledged. Truncating it would discard durable
//! history from every later segment, so strict replay refuses instead and
//! leaves the evidence untouched. Salvaging the valid prefix is an explicit
//! operator decision ([`ReplayPolicy::SalvagePrefix`]).
//!
//! A damaged record in the tail segment looks the same whether its append was
//! torn or the medium rotted after it was acknowledged. The index settles it:
//! it only applies records after their sync, so damage below its cursor is
//! acknowledged history, and the writer refuses that too instead of cutting it
//! ([`JournalIntegrity::DamagedTail`]).

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::durability::Durability;
use crate::error::JournalIntegrity;
use crate::journal::frame::{self, FrameOutcome};
use crate::journal::segment::{self, SegmentHeader, SEGMENT_HEADER_LEN};
use crate::{Error, Lsn, NodeId, Result};

/// Journal bytes that may hold acknowledged history and were set aside: whole
/// segments beyond a salvage point, and cut tails with an intact record in
/// them. They are renamed or copied, never deleted, and while one exists
/// garbage collection keeps every payload it may still name.
pub const ORPHAN_EXT: &str = "orphan";

/// The cut tail of an append that never finished. Kept for forensics only: no
/// intact record is in it. The newest [`TORN_TAILS_KEPT`] are kept.
pub const TORN_EXT: &str = "torn";

/// How many `*.torn` files recovery leaves behind.
pub const TORN_TAILS_KEPT: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentInfo {
    pub path: PathBuf,
    pub first_lsn: Lsn,
}

/// Where the journal stops being trustworthy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Truncation {
    pub path: PathBuf,
    /// Byte offset of the first untrustworthy byte. An offset below the segment
    /// header length means the segment itself never finished being created.
    pub offset: u64,
    /// LSN of the first record that can no longer be read.
    pub lsn: Lsn,
    pub reason: &'static str,
}

impl Truncation {
    /// Refuse this repair if it would cut a record below `index_next`, the
    /// first LSN the index has not applied.
    pub fn refuse_below(&self, index_next: Lsn) -> Result<()> {
        if self.lsn >= index_next {
            return Ok(());
        }
        Err(JournalIntegrity::DamagedTail {
            path: self.path.clone(),
            offset: self.offset,
            reason: self.reason,
            lsn: self.lsn,
            index_next,
        }
        .into())
    }
}

#[derive(Debug, Default, Clone)]
pub struct ReplayOutcome {
    pub last_lsn: Option<Lsn>,
    /// LSN the next appended record will receive.
    pub next_lsn: Lsn,
    pub records: u64,
    pub truncation: Option<Truncation>,
    /// Segments sitting beyond a truncation point. Their contents were never
    /// validly reachable, so they are set aside rather than replayed.
    pub superseded: Vec<PathBuf>,
    /// Where the bytes a repair removed from the journal were kept.
    pub set_aside: Vec<PathBuf>,
}

/// What replay may do when it finds damage before the tail segment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReplayPolicy {
    /// Repair only a torn tail in the newest segment. Damage in any closed
    /// segment is reported as [`JournalIntegrity::DamagedHistory`] and nothing
    /// on disk is changed.
    #[default]
    Strict,
    /// Keep the valid prefix: truncate at the first damaged frame wherever it
    /// is and set every later segment aside. This discards acknowledged
    /// history and must only run on an explicit operator request.
    SalvagePrefix,
}

/// Segment files in LSN order. Anything else in the directory is left alone.
pub fn list_segments(dir: &Path) -> Result<Vec<SegmentInfo>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| Error::io(dir, e))? {
        let path = entry.map_err(|e| Error::io(dir, e))?.path();
        if let Some(first_lsn) = segment::parse_segment_file_name(&path) {
            out.push(SegmentInfo { path, first_lsn });
        }
    }
    out.sort_by_key(|s| s.first_lsn);
    Ok(out)
}

/// Walk the journal, handing every record at or above `from_lsn` to `visit`.
///
/// Records below `from_lsn` are still framed and checksummed, because that is
/// how positions and therefore LSNs are established, but they are not visited.
///
/// This function does not modify anything. Apply the returned truncation with
/// [`apply_truncation`].
pub fn replay<F>(dir: &Path, expect_node: NodeId, from_lsn: Lsn, visit: F) -> Result<ReplayOutcome>
where
    F: FnMut(Lsn, u8, u8, &[u8]) -> Result<()>,
{
    replay_with(dir, expect_node, from_lsn, ReplayPolicy::Strict, visit)
}

/// [`replay`] with an explicit policy for damage before the tail segment.
pub fn replay_with<F>(
    dir: &Path,
    expect_node: NodeId,
    from_lsn: Lsn,
    policy: ReplayPolicy,
    mut visit: F,
) -> Result<ReplayOutcome>
where
    F: FnMut(Lsn, u8, u8, &[u8]) -> Result<()>,
{
    let segments = list_segments(dir)?;
    let mut outcome = ReplayOutcome::default();
    let mut scratch: Vec<u8> = Vec::new();
    let mut expected_first_lsn: Option<Lsn> = None;
    let tail_index = segments.len().saturating_sub(1);

    // Damage in the tail is a torn append and is repaired. Damage anywhere
    // else is refused unless the operator asked to salvage.
    let damaged = |index: usize, truncation: Truncation| -> Result<Truncation> {
        if index == tail_index || policy == ReplayPolicy::SalvagePrefix {
            Ok(truncation)
        } else {
            Err(JournalIntegrity::DamagedHistory {
                path: truncation.path,
                offset: truncation.offset,
                reason: truncation.reason,
                later_segments: tail_index - index,
            }
            .into())
        }
    };

    for (index, info) in segments.iter().enumerate() {
        if outcome.truncation.is_some() {
            outcome.superseded.push(info.path.clone());
            continue;
        }

        let file = File::open(&info.path).map_err(|e| Error::io(&info.path, e))?;
        let file_len = file.metadata().map_err(|e| Error::io(&info.path, e))?.len();

        // A segment without a readable header holds nothing that can be
        // placed in the LSN sequence, so the journal ends before it.
        let headerless = |reason: &'static str| Truncation {
            path: info.path.clone(),
            offset: 0,
            lsn: expected_first_lsn.unwrap_or(info.first_lsn),
            reason,
        };

        if file_len < SEGMENT_HEADER_LEN as u64 {
            let truncation = headerless("segment header never finished being written");
            outcome.next_lsn = truncation.lsn;
            outcome.truncation = Some(damaged(index, truncation)?);
            continue;
        }

        let mut reader = BufReader::with_capacity(256 * 1024, file);
        let mut header_bytes = [0u8; SEGMENT_HEADER_LEN];
        reader
            .read_exact(&mut header_bytes)
            .map_err(|e| Error::io(&info.path, e))?;
        let header = match SegmentHeader::decode(&header_bytes, &info.path) {
            Ok(header) => header,
            Err(error @ (Error::BadMagic { .. } | Error::CorruptSegmentHeader { .. })) => {
                // The header is synced before the first append, so a tail that
                // is exactly a header long and unreadable (a filesystem may
                // extend a file before its data lands, leaving zeros) is a
                // roll the power cut short. With anything after the header
                // this is damage, and only a salvage may step over it.
                let unfinished = index == tail_index && file_len == SEGMENT_HEADER_LEN as u64;
                if !unfinished && policy != ReplayPolicy::SalvagePrefix {
                    return Err(error);
                }
                let truncation = headerless(if unfinished {
                    "segment header never finished being written"
                } else {
                    "segment header is unreadable"
                });
                outcome.next_lsn = truncation.lsn;
                outcome.truncation = Some(truncation);
                continue;
            }
            Err(error) => return Err(error),
        };

        if expect_node != NodeId::ZERO && header.node_id != expect_node {
            return Err(Error::ForeignSegment {
                path: info.path.clone(),
                found: header.node_id.to_string(),
                expected: expect_node.to_string(),
            });
        }
        if header.first_lsn != info.first_lsn {
            return Err(JournalIntegrity::LsnMismatch {
                path: info.path.clone(),
                name_lsn: info.first_lsn,
                header_lsn: header.first_lsn,
            }
            .into());
        }
        if let Some(expected) = expected_first_lsn {
            if header.first_lsn != expected {
                return Err(JournalIntegrity::Gap {
                    path: info.path.clone(),
                    expected,
                    found: header.first_lsn,
                }
                .into());
            }
        }

        let mut lsn = header.first_lsn;
        let mut offset = SEGMENT_HEADER_LEN as u64;

        loop {
            let frame_outcome = frame::read_frame(&mut reader, &mut scratch)
                .map_err(|e| Error::io(&info.path, e))?;

            match frame_outcome {
                FrameOutcome::Record { kind, flags } => {
                    if lsn >= from_lsn {
                        visit(lsn, kind, flags, &scratch)?;
                    }
                    offset += frame::frame_len(scratch.len()) as u64;
                    outcome.last_lsn = Some(lsn);
                    outcome.records += 1;
                    lsn += 1;
                }
                FrameOutcome::Incomplete => {
                    // Landing exactly on the end of the file is the normal way a
                    // segment ends. Landing short of it is a torn tail.
                    if offset < file_len {
                        outcome.truncation = Some(damaged(
                            index,
                            Truncation {
                                path: info.path.clone(),
                                offset,
                                lsn,
                                reason: "torn record at segment tail",
                            },
                        )?);
                    }
                    break;
                }
                FrameOutcome::Corrupt(reason) => {
                    outcome.truncation = Some(damaged(
                        index,
                        Truncation {
                            path: info.path.clone(),
                            offset,
                            lsn,
                            reason,
                        },
                    )?);
                    break;
                }
            }
        }

        expected_first_lsn = Some(lsn);
        outcome.next_lsn = lsn;
    }

    Ok(outcome)
}

/// Read one closed segment to its end and report the first damage in it, if
/// any, as `(offset, reason)`. Returns the bytes read alongside.
///
/// Only meaningful for a segment that is no longer appended to.
pub fn verify_closed_segment(path: &Path) -> Result<(u64, Option<(u64, &'static str)>)> {
    let io = |e| Error::io(path, e);
    let file = File::open(path).map_err(io)?;
    let file_len = file.metadata().map_err(io)?.len();
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut header = [0u8; SEGMENT_HEADER_LEN];
    match reader.read_exact(&mut header) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Ok((file_len, Some((0, "segment header is cut short"))));
        }
        Err(e) => return Err(io(e)),
    }
    if SegmentHeader::decode(&header, path).is_err() {
        return Ok((file_len, Some((0, "segment header is unreadable"))));
    }
    let mut offset = SEGMENT_HEADER_LEN as u64;
    let mut scratch = Vec::new();
    loop {
        let damage = match frame::read_frame(&mut reader, &mut scratch).map_err(io)? {
            FrameOutcome::Record { .. } => {
                offset += frame::frame_len(scratch.len()) as u64;
                continue;
            }
            FrameOutcome::Incomplete if offset == file_len => None,
            FrameOutcome::Incomplete => Some((offset, "incomplete record in a closed segment")),
            FrameOutcome::Corrupt(reason) => Some((offset, reason)),
        };
        return Ok((file_len, damage));
    }
}

/// Make a replay outcome true on disk, and report where the removed bytes went.
///
/// Truncates the damaged segment and sets aside anything beyond it. No byte is
/// destroyed without a durable copy beside the journal first: what replay could
/// not read is normally an append nobody was told about, but it is also what a
/// damaged acknowledged record looks like.
///
/// The one exception is a torn tail with no intact record in it when the copy
/// cannot be made, on a full disk for example. Refusing to start over a few
/// unreadable bytes would be worse than losing them.
pub fn apply_truncation<D: Durability>(
    dir: &Path,
    truncation: &Truncation,
    superseded: &[PathBuf],
    durability: &D,
) -> Result<Vec<PathBuf>> {
    let mut kept = Vec::new();
    // Newest first, and before the cut: a crash part-way leaves a shorter run
    // of segments ending in the same damage, which the next attempt repairs.
    // Cutting first would leave a gap in front of segments still in place.
    for path in superseded.iter().rev() {
        kept.push(set_aside(path, ORPHAN_EXT)?);
        crate::failpoint!("journal.after_segment_set_aside");
    }
    if !superseded.is_empty() {
        durability.sync_dir(dir).map_err(|e| Error::io(dir, e))?;
    }
    if truncation.offset < SEGMENT_HEADER_LEN as u64 {
        let len = std::fs::metadata(&truncation.path)
            .map_err(|e| Error::io(&truncation.path, e))?
            .len();
        let ext = if len <= SEGMENT_HEADER_LEN as u64 {
            TORN_EXT
        } else {
            ORPHAN_EXT
        };
        kept.push(set_aside(&truncation.path, ext)?);
    } else {
        let cut = read_from(&truncation.path, truncation.offset)?;
        let holds_records = contains_record(&cut);
        let ext = if holds_records { ORPHAN_EXT } else { TORN_EXT };
        match keep_cut_tail(dir, truncation, &cut, ext, durability) {
            Ok(path) => kept.push(path),
            Err(error) if holds_records => return Err(error),
            Err(_) => {}
        }
        crate::failpoint!("journal.after_tail_kept");
        let file = OpenOptions::new()
            .write(true)
            .open(&truncation.path)
            .map_err(|e| Error::io(&truncation.path, e))?;
        file.set_len(truncation.offset)
            .map_err(|e| Error::io(&truncation.path, e))?;
        durability
            .sync_file(&file)
            .map_err(|e| Error::io(&truncation.path, e))?;
    }

    prune_torn_tails(dir)?;

    durability.sync_dir(dir).map_err(|e| Error::io(dir, e))?;
    Ok(kept)
}

/// Journal files set aside that may still hold acknowledged history.
///
/// Until the operator moves them away, the payloads they name must survive:
/// they are what a later recovery would need.
pub fn list_orphans(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = list_by_extension(dir, |ext| ext.starts_with(ORPHAN_EXT))?;
    // Older versions also renamed a segment whose header never landed. It is
    // at most a header long and names nothing.
    out.retain(|path| {
        std::fs::metadata(path).map_or(true, |meta| meta.len() > SEGMENT_HEADER_LEN as u64)
            || path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| stem.contains(CUT_MARK))
    });
    Ok(out)
}

/// Separates the segment name from the byte offset in a cut tail's file name.
const CUT_MARK: &str = "-at-";

fn list_by_extension(dir: &Path, wanted: impl Fn(&str) -> bool) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| Error::io(dir, e))? {
        let path = entry.map_err(|e| Error::io(dir, e))?.path();
        if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(&wanted)
        {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

fn read_from(path: &Path, offset: u64) -> Result<Vec<u8>> {
    let mut file = File::open(path).map_err(|e| Error::io(path, e))?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| Error::io(path, e))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| Error::io(path, e))?;
    Ok(bytes)
}

/// Whether any whole, checksummed record starts anywhere in `bytes`.
///
/// This never decides what is replayed, only how carefully the bytes are kept.
fn contains_record(bytes: &[u8]) -> bool {
    (0..bytes.len().saturating_sub(frame::FRAME_HEADER_LEN - 1)).any(|start| {
        frame::looks_like_record(&bytes[start..])
            && matches!(
                frame::read_frame(&mut &bytes[start..], &mut Vec::new()),
                Ok(FrameOutcome::Record { .. })
            )
    })
}

/// Write `cut` to its own file in `dir` and make it durable.
fn keep_cut_tail<D: Durability>(
    dir: &Path,
    truncation: &Truncation,
    cut: &[u8],
    ext: &str,
    durability: &D,
) -> Result<PathBuf> {
    let stem = truncation
        .path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let target = unused_name(
        &dir.join(format!("{stem}{CUT_MARK}{}", truncation.offset)),
        ext,
    );
    let write = || -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)?;
        file.write_all(cut)?;
        durability.sync_file(&file)?;
        durability.sync_dir(dir)
    };
    if let Err(e) = write() {
        let _ = std::fs::remove_file(&target);
        return Err(Error::io(&target, e));
    }
    Ok(target)
}

/// Keep only the newest torn tails. File names sort in LSN order.
fn prune_torn_tails(dir: &Path) -> Result<()> {
    let torn = list_by_extension(dir, |ext| ext.starts_with(TORN_EXT))?;
    let excess = torn.len().saturating_sub(TORN_TAILS_KEPT);
    for path in &torn[..excess] {
        std::fs::remove_file(path).map_err(|e| Error::io(path, e))?;
    }
    Ok(())
}

fn set_aside(path: &Path, ext: &str) -> Result<PathBuf> {
    let target = unused_name(&path.with_extension(""), ext);
    std::fs::rename(path, &target).map_err(|e| Error::io(path, e))?;
    Ok(target)
}

/// `base.ext`, or `base.ext1`, `base.ext2`... if that is taken.
fn unused_name(base: &Path, ext: &str) -> PathBuf {
    let mut target = base.with_extension(ext);
    let mut n = 0u32;
    while target.exists() {
        n += 1;
        target = base.with_extension(format!("{ext}{n}"));
    }
    target
}
