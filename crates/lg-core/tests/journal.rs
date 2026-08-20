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

#[test]
fn a_segment_beyond_a_truncation_is_set_aside_not_deleted() {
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
    let first = segments[0].path.clone();
    let later_count = segments.len() - 1;

    // Damage the first segment, leaving the later ones intact.
    {
        let mut bytes = std::fs::read(&first).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(&first, &bytes).unwrap();
    }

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
