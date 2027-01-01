//! Journal recovery tests.
//!
//! These are not yet the crash harness — they inject damage directly rather than
//! killing a process — but they pin the properties the harness will later assert
//! under real signals:
//!
//! - nothing acknowledged is ever lost,
//! - nothing unacknowledged ever appears,
//! - and recovery never reaches past the first damaged byte.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use lg_core::durability::PlatformDurability;
use lg_core::journal::{
    self, frame, Body, ChunkRef, JournalConfig, JournalWriter, ObjectCommit, ObjectId, Record,
    SEGMENT_HEADER_LEN,
};
use lg_core::{Blake3, Error, Lsn, NodeId};

const NODE: NodeId = NodeId::from_bytes([7u8; 16]);

type Visited = Vec<(Lsn, u8, Vec<u8>)>;

/// Open the journal, collecting every record replay hands back.
fn open(
    dir: &Path,
    config: JournalConfig,
) -> (
    JournalWriter<PlatformDurability>,
    Visited,
    journal::ReplayOutcome,
) {
    let mut seen: Visited = Vec::new();
    let (writer, outcome) = JournalWriter::open_with(
        dir,
        NODE,
        PlatformDurability,
        config,
        0,
        |lsn, kind, _flags, payload| {
            seen.push((lsn, kind, payload.to_vec()));
            Ok(())
        },
    )
    .expect("journal opens");
    (writer, seen, outcome)
}

fn tail_segment(dir: &Path) -> PathBuf {
    journal::list_segments(dir)
        .expect("segments list")
        .pop()
        .expect("at least one segment")
        .path
}

fn append_raw(path: &Path, bytes: &[u8]) {
    let mut f = OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open tail");
    f.write_all(bytes).expect("append raw bytes");
}

fn len_of(path: &Path) -> u64 {
    std::fs::metadata(path).expect("metadata").len()
}

#[test]
fn records_survive_a_clean_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    {
        let (mut w, seen, outcome) = open(dir, JournalConfig::default());
        assert!(seen.is_empty());
        assert_eq!(outcome.next_lsn, 0);
        assert_eq!(w.append(1, 0, b"alpha").unwrap(), 0);
        assert_eq!(w.append(1, 0, b"beta").unwrap(), 1);
        assert_eq!(w.append(1, 0, b"gamma").unwrap(), 2);
        w.sync().unwrap();
    }

    let (w, seen, outcome) = open(dir, JournalConfig::default());
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0], (0, 1, b"alpha".to_vec()));
    assert_eq!(seen[2], (2, 1, b"gamma".to_vec()));
    assert_eq!(w.next_lsn(), 3);
    assert_eq!(outcome.last_lsn, Some(2));
    assert!(
        outcome.truncation.is_none(),
        "a cleanly closed segment is not a torn tail"
    );
}

#[test]
fn torn_tail_is_truncated_on_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let good_len;
    {
        let (mut w, _, _) = open(dir, JournalConfig::default());
        w.append(1, 0, b"alpha").unwrap();
        w.append(1, 0, b"beta").unwrap();
        w.sync().unwrap();
        good_len = len_of(w.current_segment());
    }

    // A frame header that never got its payload.
    let seg = tail_segment(dir);
    append_raw(&seg, &[0xff, 0x00, 0x00]);
    assert!(len_of(&seg) > good_len);

    let (w, seen, outcome) = open(dir, JournalConfig::default());
    assert_eq!(seen.len(), 2, "both acknowledged records survive");
    assert_eq!(w.next_lsn(), 2);
    assert!(outcome.truncation.is_some());
    assert_eq!(
        len_of(&seg),
        good_len,
        "truncation must land on disk, not just in memory"
    );
}

#[test]
fn a_corrupt_checksum_ends_replay() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let len_after_two;
    {
        let (mut w, _, _) = open(dir, JournalConfig::default());
        w.append(1, 0, b"alpha").unwrap();
        w.append(1, 0, b"beta").unwrap();
        w.sync().unwrap();
        len_after_two = len_of(w.current_segment());
        w.append(1, 0, b"gamma").unwrap();
        w.sync().unwrap();
    }

    // Flip the last payload byte of the third record.
    let seg = tail_segment(dir);
    {
        let mut bytes = std::fs::read(&seg).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(&seg, &bytes).unwrap();
    }

    let (w, seen, outcome) = open(dir, JournalConfig::default());
    assert_eq!(seen.len(), 2, "the damaged record is not handed back");
    assert_eq!(w.next_lsn(), 2);
    assert_eq!(
        outcome.truncation.as_ref().map(|t| t.reason),
        Some("checksum mismatch")
    );
    assert_eq!(len_of(&seg), len_after_two);
}

/// The rule that matters most: some devices retire sectors out of order, so a
/// perfectly valid record can sit beyond a torn one. Replaying it would
/// resurrect state that was never acknowledged to anybody.
#[test]
fn a_valid_record_beyond_a_torn_one_is_never_replayed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let good_len;
    {
        let (mut w, _, _) = open(dir, JournalConfig::default());
        w.append(1, 0, b"alpha").unwrap();
        w.append(1, 0, b"beta").unwrap();
        w.sync().unwrap();
        good_len = len_of(w.current_segment());
    }

    let seg = tail_segment(dir);

    // A header claiming a 64 byte payload, followed by only 8 bytes of it.
    let mut torn = Vec::new();
    torn.extend_from_slice(&64u32.to_le_bytes());
    torn.extend_from_slice(&0u32.to_le_bytes());
    torn.push(1);
    torn.push(0);
    torn.extend_from_slice(&[0xaa; 8]);
    append_raw(&seg, &torn);

    // ...and then a completely well-formed record after it.
    let mut valid = Vec::new();
    frame::encode_into(&mut valid, 1, 0, b"resurrected").unwrap();
    append_raw(&seg, &valid);

    let (w, seen, outcome) = open(dir, JournalConfig::default());
    assert_eq!(seen.len(), 2);
    assert!(
        !seen.iter().any(|(_, _, p)| p == b"resurrected"),
        "replay must not scan past the first damaged frame"
    );
    assert_eq!(w.next_lsn(), 2);
    assert!(outcome.truncation.is_some());
    assert_eq!(len_of(&seg), good_len);
}

#[test]
fn segments_roll_and_lsns_stay_contiguous() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let config = JournalConfig {
        max_segment_bytes: SEGMENT_HEADER_LEN as u64 + 80,
        ..JournalConfig::default()
    };

    {
        let (mut w, _, _) = open(dir, config.clone());
        for i in 0..12u32 {
            w.append(1, 0, &i.to_le_bytes()).unwrap();
        }
        w.sync().unwrap();
    }

    let segments = journal::list_segments(dir).unwrap();
    assert!(segments.len() > 1, "expected the journal to roll");
    assert_eq!(segments[0].first_lsn, 0);

    let (w, seen, outcome) = open(dir, config);
    assert_eq!(seen.len(), 12);
    assert!(outcome.truncation.is_none());
    assert_eq!(w.next_lsn(), 12);
    for (i, (lsn, _, payload)) in seen.iter().enumerate() {
        assert_eq!(*lsn, i as Lsn, "lsns are contiguous across segments");
        assert_eq!(payload.as_slice(), &(i as u32).to_le_bytes());
    }
}

/// Build a journal that rolled into several segments, then flip the last byte
/// of the first (closed) one. Returns the segment paths and their contents
/// after the damage.
fn damaged_first_segment(dir: &Path, config: &JournalConfig) -> Vec<(PathBuf, Vec<u8>)> {
    {
        let (mut w, _, _) = open(dir, config.clone());
        for i in 0..6u32 {
            w.append(1, 0, &i.to_le_bytes()).unwrap();
        }
        w.sync().unwrap();
    }

    let segments = journal::list_segments(dir).unwrap();
    assert!(segments.len() >= 2);
    let first = segments[0].path.clone();
    {
        let mut bytes = std::fs::read(&first).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(&first, &bytes).unwrap();
    }
    segments
        .into_iter()
        .map(|s| {
            let bytes = std::fs::read(&s.path).unwrap();
            (s.path, bytes)
        })
        .collect()
}

/// A closed segment was synced before its successor existed, so damage there
/// is not a torn append. Later segments hold acknowledged history: strict
/// recovery refuses and changes nothing on disk.
#[test]
fn damage_in_a_closed_segment_is_refused_and_left_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let config = JournalConfig {
        max_segment_bytes: SEGMENT_HEADER_LEN as u64 + 40,
        ..JournalConfig::default()
    };
    let before = damaged_first_segment(dir, &config);

    let result = JournalWriter::open_with(
        dir,
        NODE,
        PlatformDurability,
        config,
        0,
        |_, _, _, _| Ok(()),
    );
    match result {
        Err(Error::Journal(lg_core::error::JournalIntegrity::DamagedHistory {
            path,
            later_segments,
            ..
        })) => {
            assert_eq!(path, before[0].0);
            assert_eq!(later_segments, before.len() - 1);
        }
        Err(other) => panic!("expected DamagedHistory, got {other}"),
        Ok(_) => panic!("damaged closed history must not open"),
    }

    for (path, bytes) in &before {
        assert_eq!(
            &std::fs::read(path).unwrap(),
            bytes,
            "strict recovery must not modify {}",
            path.display()
        );
    }
    let orphans = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.path()
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with(journal::ORPHAN_EXT))
        })
        .count();
    assert_eq!(
        orphans, 0,
        "nothing is set aside without an explicit salvage"
    );
}

/// Salvage is the explicit operator path: keep the valid prefix and set the
/// unreachable segments aside for forensics rather than destroying them.
#[test]
fn salvage_sets_segments_beyond_the_damage_aside_not_deleted() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let config = JournalConfig {
        max_segment_bytes: SEGMENT_HEADER_LEN as u64 + 40,
        replay_policy: journal::ReplayPolicy::SalvagePrefix,
        ..JournalConfig::default()
    };
    let before = damaged_first_segment(dir, &config);
    let later_count = before.len() - 1;

    let (_w, _seen, outcome) = open(dir, config);
    assert_eq!(outcome.superseded.len(), later_count);

    let orphans: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.path()
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with(journal::ORPHAN_EXT))
        })
        .collect();
    assert_eq!(
        orphans.len(),
        later_count,
        "unreachable segments are renamed, not destroyed"
    );
    // The damaged record itself was the last of its segment, so its bytes hold
    // no intact record, but they are still kept.
    assert_eq!(outcome.set_aside.len(), later_count + 1);
    for path in &outcome.set_aside {
        assert!(path.exists(), "{} was not kept", path.display());
    }
}

fn open_from(
    dir: &Path,
    from_lsn: Lsn,
    policy: journal::ReplayPolicy,
) -> lg_core::Result<(JournalWriter<PlatformDurability>, journal::ReplayOutcome)> {
    let config = JournalConfig {
        replay_policy: policy,
        ..JournalConfig::default()
    };
    JournalWriter::open_with(
        dir,
        NODE,
        PlatformDurability,
        config,
        from_lsn,
        |_, _, _, _| Ok(()),
    )
}

/// One flipped bit in a record the index already applied is rot, not a torn
/// append. Cutting there would destroy that record and everything after it.
#[test]
fn damage_below_the_index_cursor_is_refused_and_left_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    {
        let (mut w, _, _) = open(dir, JournalConfig::default());
        for i in 0..20u32 {
            w.append(1, 0, &i.to_le_bytes()).unwrap();
        }
        w.sync().unwrap();
    }
    let seg = tail_segment(dir);
    let mut bytes = std::fs::read(&seg).unwrap();
    let in_second_record = SEGMENT_HEADER_LEN + frame::frame_len(4) + frame::FRAME_HEADER_LEN;
    bytes[in_second_record] ^= 0x01;
    std::fs::write(&seg, &bytes).unwrap();

    match open_from(dir, 20, journal::ReplayPolicy::Strict) {
        Err(Error::Journal(lg_core::error::JournalIntegrity::DamagedTail {
            path,
            lsn,
            index_next,
            ..
        })) => {
            assert_eq!(path, seg);
            assert_eq!(lsn, 1);
            assert_eq!(index_next, 20);
        }
        Err(other) => panic!("expected DamagedTail, got {other}"),
        Ok(_) => panic!("rotten acknowledged history must not be cut"),
    }
    assert_eq!(std::fs::read(&seg).unwrap(), bytes, "nothing was changed");
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1);

    // The explicit salvage cuts, and keeps the cut bytes as possible history:
    // eighteen intact records sit behind the damaged one.
    let (w, outcome) = open_from(dir, 0, journal::ReplayPolicy::SalvagePrefix).unwrap();
    assert_eq!(w.next_lsn(), 1);
    let cut = SEGMENT_HEADER_LEN + frame::frame_len(4);
    assert_eq!(journal::list_orphans(dir).unwrap(), outcome.set_aside);
    assert_eq!(outcome.set_aside.len(), 1);
    assert_eq!(std::fs::read(&outcome.set_aside[0]).unwrap(), &bytes[cut..]);
}

/// Without an index to compare with, a damaged tail is still repaired, but
/// bytes that hold whole records are kept as possible history.
#[test]
fn a_cut_tail_is_kept_as_history_only_if_a_record_is_in_it() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    {
        let (mut w, _, _) = open(dir, JournalConfig::default());
        w.append(1, 0, b"alpha").unwrap();
        w.sync().unwrap();
    }
    let seg = tail_segment(dir);
    append_raw(&seg, &[0xff, 0x00, 0x00]);
    let (w, _, outcome) = open(dir, JournalConfig::default());
    drop(w);
    assert!(journal::list_orphans(dir).unwrap().is_empty());
    assert_eq!(std::fs::read(&outcome.set_aside[0]).unwrap(), [0xff, 0, 0]);

    append_raw(&seg, &[0xff; 7]);
    let mut valid = Vec::new();
    frame::encode_into(&mut valid, 1, 0, b"whole").unwrap();
    append_raw(&seg, &valid);
    let (_w, seen, _) = open(dir, JournalConfig::default());
    assert_eq!(seen.len(), 1, "nothing past the damage is replayed");
    assert_eq!(journal::list_orphans(dir).unwrap().len(), 1);
}

/// Routine torn tails must not pile up forever on a machine that loses power
/// often.
#[test]
fn only_the_newest_torn_tails_are_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for round in 0..12u8 {
        let (mut w, _, _) = open(dir, JournalConfig::default());
        w.append(1, 0, &[round]).unwrap();
        w.sync().unwrap();
        drop(w);
        append_raw(&tail_segment(dir), &[round; 5]);
    }
    let (w, _, outcome) = open(dir, JournalConfig::default());
    assert_eq!(w.next_lsn(), 12);
    assert_eq!(std::fs::read(&outcome.set_aside[0]).unwrap(), [11u8; 5]);
    let torn = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok()?.path().extension()?.to_str().map(str::to_owned))
        .filter(|ext| ext.starts_with(journal::TORN_EXT))
        .count();
    assert_eq!(torn, 8);
}

/// Power lost while rolling can leave the new segment a full header long but
/// all zeros. No record was ever in it, so it must not stop recovery.
#[test]
fn a_zero_filled_tail_header_is_an_unfinished_roll() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    {
        let (mut w, _, _) = open(dir, JournalConfig::default());
        w.append(1, 0, b"alpha").unwrap();
        w.append(1, 0, b"beta").unwrap();
        w.sync().unwrap();
    }
    let unfinished = dir.join("0000000000000002.jrn");
    std::fs::write(&unfinished, [0u8; SEGMENT_HEADER_LEN]).unwrap();

    let (mut w, seen, outcome) = open(dir, JournalConfig::default());
    assert_eq!(seen.len(), 2);
    assert!(outcome.truncation.is_some());
    assert_eq!(w.next_lsn(), 2);
    assert!(journal::list_orphans(dir).unwrap().is_empty());
    w.append(1, 0, b"gamma").unwrap();
    w.sync().unwrap();
    drop(w);
    let (_w, seen, outcome) = open(dir, JournalConfig::default());
    assert_eq!(seen.len(), 3);
    assert!(outcome.truncation.is_none());
}

/// A header that became unreadable with records behind it is damage. Strict
/// recovery refuses; an explicit salvage sets the segment aside.
#[test]
fn an_unreadable_header_with_records_behind_it_needs_a_salvage() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let config = JournalConfig {
        max_segment_bytes: SEGMENT_HEADER_LEN as u64 + 40,
        ..JournalConfig::default()
    };
    {
        let (mut w, _, _) = open(dir, config);
        for i in 0..6u32 {
            w.append(1, 0, &i.to_le_bytes()).unwrap();
        }
        w.sync().unwrap();
    }
    let seg = tail_segment(dir);
    let first_lsn = journal::list_segments(dir)
        .unwrap()
        .last()
        .unwrap()
        .first_lsn;
    let mut bytes = std::fs::read(&seg).unwrap();
    bytes[20] ^= 0x10;
    std::fs::write(&seg, &bytes).unwrap();

    assert!(matches!(
        open_from(dir, 0, journal::ReplayPolicy::Strict),
        Err(Error::CorruptSegmentHeader { .. })
    ));
    assert_eq!(std::fs::read(&seg).unwrap(), bytes);

    let (w, outcome) = open_from(dir, 0, journal::ReplayPolicy::SalvagePrefix).unwrap();
    assert_eq!(w.next_lsn(), first_lsn);
    assert_eq!(journal::list_orphans(dir).unwrap(), outcome.set_aside);
    assert_eq!(std::fs::read(&outcome.set_aside[0]).unwrap(), bytes);
}

/// A torn tail in the newest segment is still repaired automatically even
/// when older segments exist.
#[test]
fn a_torn_tail_after_a_roll_is_still_repaired() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let config = JournalConfig {
        max_segment_bytes: SEGMENT_HEADER_LEN as u64 + 40,
        ..JournalConfig::default()
    };
    {
        let (mut w, _, _) = open(dir, config.clone());
        for i in 0..6u32 {
            w.append(1, 0, &i.to_le_bytes()).unwrap();
        }
        w.sync().unwrap();
    }
    let segments = journal::list_segments(dir).unwrap();
    assert!(segments.len() >= 2);
    let tail = tail_segment(dir);
    let good_len = len_of(&tail);
    append_raw(&tail, &[0xff, 0x00, 0x00]);

    let (w, seen, outcome) = open(dir, config);
    assert_eq!(seen.len(), 6, "every synced record survives");
    assert_eq!(w.next_lsn(), 6);
    assert!(outcome.truncation.is_some());
    assert!(outcome.superseded.is_empty());
    assert_eq!(len_of(&tail), good_len);
}

#[test]
fn an_oversized_record_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut w, _, _) = open(tmp.path(), JournalConfig::default());

    let huge = vec![0u8; frame::MAX_RECORD_LEN + 1];
    match w.append(1, 0, &huge) {
        Err(Error::RecordTooLarge { len, max }) => {
            assert_eq!(len, frame::MAX_RECORD_LEN + 1);
            assert_eq!(max, frame::MAX_RECORD_LEN);
        }
        other => panic!("expected RecordTooLarge, got {other:?}"),
    }
    assert_eq!(w.next_lsn(), 0, "a refused record consumes no lsn");
}

#[test]
fn a_batch_with_a_refused_record_writes_none_of_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut w, _, _) = open(tmp.path(), JournalConfig::default());
    let note = |text: String| Record::Annotation(journal::Annotation { text });

    // The first record is fine; the second is over the frame limit. Writing
    // the first anyway would let a later sync make it history although the
    // caller was told the batch failed.
    let batch = [
        note("fits".to_string()),
        note("x".repeat(frame::MAX_RECORD_LEN + 1)),
    ];
    assert!(matches!(
        w.append_all(&batch),
        Err(Error::RecordTooLarge { .. })
    ));
    assert_eq!(w.next_lsn(), 0);
    assert_eq!(w.unsynced(), 0);
    w.sync().unwrap();
    drop(w);

    let (w, seen, _) = open(tmp.path(), JournalConfig::default());
    assert!(
        seen.is_empty(),
        "nothing of a refused batch may be replayed"
    );
    assert_eq!(w.next_lsn(), 0);
}

#[test]
fn unknown_optional_kinds_are_skipped_and_unknown_critical_kinds_abort() {
    // Optional: a build that does not understand it carries on.
    assert!(matches!(Record::decode(200, &[], 0), Ok(None)));

    // Critical: continuing would silently drop state a newer build wrote.
    match Record::decode(99, &[], 42) {
        Err(Error::UnknownCriticalKind { kind, lsn }) => {
            assert_eq!(kind, 99);
            assert_eq!(lsn, 42);
        }
        other => panic!("expected UnknownCriticalKind, got {other:?}"),
    }
}

#[test]
fn records_round_trip_through_the_codec() {
    let commit = Record::ObjectCommit(ObjectCommit {
        object_id: ObjectId([3u8; 16]),
        name: "photos/cat.jpg".to_string(),
        version: 4,
        size: 12,
        content_hash: Blake3::from_bytes([9u8; 32]),
        body: Body::Chunked(vec![
            ChunkRef {
                hash: Blake3::from_bytes([1u8; 32]),
                len: 8,
            },
            ChunkRef {
                hash: Blake3::from_bytes([2u8; 32]),
                len: 4,
            },
        ]),
        user_meta: vec![("content-type".into(), "image/jpeg".into())],
        created_at_unix_ms: 1_700_000_000_000,
        crypto_scheme: 0,
    });

    let payload = commit.encode().unwrap();
    let decoded = Record::decode(commit.kind(), &payload, 0).unwrap().unwrap();
    assert_eq!(decoded, commit);
}

/// A manifest whose lengths do not sum to its size is a bug that would otherwise
/// only surface as a short read months later.
#[test]
fn a_manifest_that_contradicts_itself_is_refused() {
    let bad = Record::ObjectCommit(ObjectCommit {
        object_id: ObjectId([1u8; 16]),
        name: "wrong.bin".to_string(),
        version: 1,
        size: 100,
        content_hash: Blake3::from_bytes([0u8; 32]),
        body: Body::Chunked(vec![ChunkRef {
            hash: Blake3::from_bytes([1u8; 32]),
            len: 8,
        }]),
        user_meta: Vec::new(),
        created_at_unix_ms: 0,
        crypto_scheme: 0,
    });

    assert!(matches!(bad.encode(), Err(Error::Encode(_))));
}

#[test]
fn an_inline_body_over_the_threshold_is_refused() {
    let too_big = vec![0u8; journal::INLINE_MAX + 1];
    let bad = Record::ObjectCommit(ObjectCommit {
        object_id: ObjectId([1u8; 16]),
        name: "big.bin".to_string(),
        version: 1,
        size: too_big.len() as u64,
        content_hash: Blake3::from_bytes([0u8; 32]),
        body: Body::Inline(too_big),
        user_meta: Vec::new(),
        created_at_unix_ms: 0,
        crypto_scheme: 0,
    });

    assert!(matches!(bad.encode(), Err(Error::InlineTooLarge { .. })));
}

#[test]
fn a_journal_written_by_another_node_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    {
        let (mut w, _, _) = open(dir, JournalConfig::default());
        w.append(1, 0, b"alpha").unwrap();
        w.sync().unwrap();
    }

    let other = NodeId::from_bytes([8u8; 16]);
    let result = journal::replay(dir, other, 0, |_, _, _, _| Ok(()));
    assert!(matches!(result, Err(Error::ForeignSegment { .. })));
}

/// Durability that can be told to fail its next file syncs.
#[derive(Clone, Default)]
struct FlakyDurability {
    fail_sync: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl lg_core::durability::Durability for FlakyDurability {
    fn sync_file(&self, file: &std::fs::File) -> std::io::Result<()> {
        if self.fail_sync.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(std::io::Error::other("injected fsync failure"));
        }
        PlatformDurability.sync_file(file)
    }
    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        PlatformDurability.sync_dir(dir)
    }
    fn atomic_replace(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        PlatformDurability.atomic_replace(from, to)
    }
    fn try_lock_file(&self, file: &std::fs::File) -> std::io::Result<bool> {
        PlatformDurability.try_lock_file(file)
    }
    fn unlock_file(&self, file: &std::fs::File) -> std::io::Result<()> {
        PlatformDurability.unlock_file(file)
    }
    fn describe(&self) -> &str {
        "flaky test durability"
    }
}

/// After a failed fsync the kernel may have dropped the dirty pages and a
/// retried fsync can report success for data that is gone. The writer must
/// refuse every later append and sync until it is reopened, so no later
/// acknowledgement can sit behind lost bytes.
#[test]
fn a_failed_sync_stops_the_writer_until_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let durability = FlakyDurability::default();

    let (mut w, _) =
        JournalWriter::open(dir, NODE, durability.clone(), JournalConfig::default()).unwrap();
    w.append(1, 0, b"acknowledged").unwrap();
    w.sync().unwrap();

    durability
        .fail_sync
        .store(true, std::sync::atomic::Ordering::SeqCst);
    w.append(1, 0, b"never acknowledged").unwrap();
    assert!(w.sync().is_err(), "the injected failure surfaces");
    assert!(w.is_failed());

    // The device recovers, but the writer must not trust it again.
    durability
        .fail_sync
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        w.append(1, 0, b"later"),
        Err(Error::JournalUnusable { .. })
    ));
    assert!(matches!(w.sync(), Err(Error::JournalUnusable { .. })));
    assert!(matches!(w.force_roll(), Err(Error::JournalUnusable { .. })));
    drop(w);

    // Reopening replays the journal: the acknowledged record is intact and the
    // writer is usable again. The unacknowledged one may or may not be there,
    // but it is either whole or absent.
    let (mut w, seen, _) = open(dir, JournalConfig::default());
    assert_eq!(seen[0].2, b"acknowledged".to_vec());
    assert!(seen.len() <= 2);
    assert!(!seen.iter().any(|(_, _, p)| p == b"later"));
    w.append(1, 0, b"after reopen").unwrap();
    w.sync().unwrap();
}
