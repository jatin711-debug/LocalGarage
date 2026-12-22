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

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use crate::durability::Durability;
use crate::error::JournalIntegrity;
use crate::journal::frame::{self, FrameOutcome};
use crate::journal::segment::{self, SegmentHeader, SEGMENT_HEADER_LEN};
use crate::{Error, Lsn, NodeId, Result};

/// Segments set aside for forensics are renamed, never deleted.
pub const ORPHAN_EXT: &str = "orphan";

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
    pub reason: &'static str,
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

        if file_len < SEGMENT_HEADER_LEN as u64 {
            outcome.truncation = Some(damaged(
                index,
                Truncation {
                    path: info.path.clone(),
                    offset: 0,
                    reason: "segment header never finished being written",
                },
            )?);
            continue;
        }

        let mut reader = BufReader::with_capacity(256 * 1024, file);
        let mut header_bytes = [0u8; SEGMENT_HEADER_LEN];
        reader
            .read_exact(&mut header_bytes)
            .map_err(|e| Error::io(&info.path, e))?;
        let header = SegmentHeader::decode(&header_bytes, &info.path)?;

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

/// Make a replay outcome true on disk.
///
/// Truncates the damaged segment and sets aside anything beyond it. Segments are
/// renamed rather than deleted: their contents were never acknowledged to a
/// client, but they are still evidence about what went wrong.
pub fn apply_truncation<D: Durability>(
    dir: &Path,
    truncation: &Truncation,
    superseded: &[PathBuf],
    durability: &D,
) -> Result<()> {
    if truncation.offset < SEGMENT_HEADER_LEN as u64 {
        set_aside(&truncation.path)?;
    } else {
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

    for path in superseded {
        set_aside(path)?;
    }

    durability.sync_dir(dir).map_err(|e| Error::io(dir, e))?;
    Ok(())
}

fn set_aside(path: &Path) -> Result<()> {
    let mut target = path.with_extension(ORPHAN_EXT);
    let mut n = 0u32;
    while target.exists() {
        n += 1;
        target = path.with_extension(format!("{ORPHAN_EXT}{n}"));
    }
    std::fs::rename(path, &target).map_err(|e| Error::io(path, e))
}
