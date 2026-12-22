//! Index tests.
//!
//! The index is a materialized view, so almost every test here is really a test
//! of one property: applying the journal twice must be indistinguishable from
//! applying it once.

use std::path::Path;

use lg_core::index::Index;
use lg_core::journal::{
    Body, Checkpoint, ChunkRef, ConfigSet, ObjectCommit, ObjectDelete, ObjectId, ObjectPurge,
    ObjectRestore, Record,
};
use lg_core::{Blake3, Error, NodeId};

fn index() -> Index {
    Index::open(Path::new(":memory:")).unwrap()
}

fn chunk(seed: u8, len: u32) -> ChunkRef {
    ChunkRef {
        hash: Blake3::from_bytes([seed; 32]),
        len,
    }
}

fn commit(name: &str, object: u8, version: u64, chunks: &[ChunkRef]) -> Record {
    let size = chunks.iter().map(|c| u64::from(c.len)).sum();
    Record::ObjectCommit(ObjectCommit {
        object_id: ObjectId([object; 16]),
        name: name.to_string(),
        version,
        size,
        content_hash: Blake3::from_bytes([object; 32]),
        body: Body::Chunked(chunks.to_vec()),
        user_meta: Vec::new(),
        created_at_unix_ms: 1_000,
        crypto_scheme: 0,
    })
}

fn inline_commit(name: &str, object: u8, version: u64, bytes: &[u8]) -> Record {
    Record::ObjectCommit(ObjectCommit {
        object_id: ObjectId([object; 16]),
        name: name.to_string(),
        version,
        size: bytes.len() as u64,
        content_hash: Blake3::of(bytes),
        body: Body::Inline(bytes.to_vec()),
        user_meta: vec![("content-type".into(), "text/plain".into())],
        created_at_unix_ms: 1_000,
        crypto_scheme: 0,
    })
}

fn delete(name: &str, object: u8, version: Option<u64>, at: u64) -> Record {
    Record::ObjectDelete(ObjectDelete {
        object_id: ObjectId([object; 16]),
        name: name.to_string(),
        version,
        deleted_at_unix_ms: at,
    })
}

#[test]
fn an_empty_index_resumes_from_the_beginning() {
    let idx = index();
    assert_eq!(idx.last_applied_lsn().unwrap(), None);
    assert_eq!(idx.resume_from().unwrap(), 0);
}

#[test]
fn a_commit_becomes_the_head_and_advances_the_cursor() {
    let mut idx = index();
    assert!(idx
        .apply(0, &commit("photos/a.jpg", 1, 1, &[chunk(9, 10)]))
        .unwrap());

    let head = idx.head("photos/a.jpg").unwrap().expect("head exists");
    assert_eq!(head.version, 1);
    assert_eq!(head.size, 10);
    assert_eq!(head.lsn, 0);
    assert_eq!(head.deleted_at_unix_ms, None);

    assert_eq!(idx.last_applied_lsn().unwrap(), Some(0));
    assert_eq!(idx.resume_from().unwrap(), 1);
}

/// The property the whole design rests on. Replay runs on every boot, so
/// applying a record a second time has to be a no-op rather than a doubling.
#[test]
fn applying_a_record_at_or_below_the_cursor_does_nothing() {
    let mut idx = index();
    let record = commit("a", 1, 1, &[chunk(9, 10)]);

    assert!(idx.apply(0, &record).unwrap());
    assert!(!idx.apply(0, &record).unwrap(), "same lsn is refused");

    let state = idx.chunk_state(&chunk(9, 10).hash).unwrap().unwrap();
    assert_eq!(state.refcount, 1, "the reference was not taken twice");
    assert_eq!(idx.last_applied_lsn().unwrap(), Some(0));
}

#[test]
fn a_later_commit_takes_the_head() {
    let mut idx = index();
    idx.apply(0, &commit("doc", 1, 1, &[chunk(1, 4)])).unwrap();
    idx.apply(1, &commit("doc", 1, 2, &[chunk(2, 8)])).unwrap();

    let head = idx.head("doc").unwrap().unwrap();
    assert_eq!(head.version, 2);
    assert_eq!(head.size, 8);
    assert_eq!(idx.versions_of("doc").unwrap().len(), 2);
}

#[test]
fn deleting_a_version_releases_its_references_and_starts_the_grace_period() {
    let mut idx = index();
    let c = chunk(5, 16);
    idx.apply(0, &commit("gone", 1, 1, &[c])).unwrap();
    assert_eq!(idx.chunk_state(&c.hash).unwrap().unwrap().refcount, 1);

    idx.apply(1, &delete("gone", 1, Some(1), 5_000)).unwrap();

    let state = idx.chunk_state(&c.hash).unwrap().unwrap();
    assert_eq!(state.refcount, 0);
    assert_eq!(state.tombstoned_at_unix_ms, Some(5_000));
    assert!(idx.head("gone").unwrap().is_none(), "head is gone");
}

#[test]
fn deleting_the_head_falls_back_to_an_earlier_live_version() {
    let mut idx = index();
    idx.apply(0, &commit("doc", 1, 1, &[chunk(1, 4)])).unwrap();
    idx.apply(1, &commit("doc", 1, 2, &[chunk(2, 8)])).unwrap();
    idx.apply(2, &delete("doc", 1, Some(2), 5_000)).unwrap();

    let head = idx.head("doc").unwrap().expect("v1 is still live");
    assert_eq!(head.version, 1);
}

#[test]
fn deleting_without_a_version_tombstones_every_live_version() {
    let mut idx = index();
    let a = chunk(1, 4);
    let b = chunk(2, 8);
    idx.apply(0, &commit("doc", 1, 1, &[a])).unwrap();
    idx.apply(1, &commit("doc", 1, 2, &[b])).unwrap();

    idx.apply(2, &delete("doc", 1, None, 7_000)).unwrap();

    assert!(idx.head("doc").unwrap().is_none());
    assert_eq!(idx.chunk_state(&a.hash).unwrap().unwrap().refcount, 0);
    assert_eq!(idx.chunk_state(&b.hash).unwrap().unwrap().refcount, 0);
}

#[test]
fn restore_resurrects_a_deleted_version_and_purge_removes_its_manifest() {
    let mut idx = index();
    let c = chunk(8, 16);
    idx.apply(0, &commit("recover", 8, 1, &[c])).unwrap();
    idx.apply(1, &delete("recover", 8, Some(1), 5_000)).unwrap();
    assert!(idx.head("recover").unwrap().is_none());

    idx.apply(
        2,
        &Record::ObjectRestore(ObjectRestore {
            object_id: ObjectId([8; 16]),
            name: "recover".into(),
            version: 1,
            restored_at_unix_ms: 6_000,
        }),
    )
    .unwrap();
    assert_eq!(idx.head("recover").unwrap().unwrap().version, 1);
    assert_eq!(idx.chunk_state(&c.hash).unwrap().unwrap().refcount, 1);

    idx.apply(3, &delete("recover", 8, Some(1), 7_000)).unwrap();
    idx.apply(
        4,
        &Record::ObjectPurge(ObjectPurge {
            object_id: ObjectId([8; 16]),
            name: "recover".into(),
            version: 1,
            purged_at_unix_ms: 8_000,
        }),
    )
    .unwrap();
    assert!(idx.versions_of("recover").unwrap().is_empty());
    assert_eq!(idx.chunk_state(&c.hash).unwrap().unwrap().refcount, 0);
}

#[test]
fn trash_listing_is_keyset_paginated_and_excludes_live_names() {
    let mut idx = index();
    idx.apply(0, &commit("a", 1, 1, &[chunk(1, 4)])).unwrap();
    idx.apply(1, &commit("b", 2, 1, &[chunk(2, 4)])).unwrap();
    idx.apply(2, &delete("a", 1, Some(1), 5_000)).unwrap();
    idx.apply(3, &delete("b", 2, Some(1), 5_000)).unwrap();

    let first = idx.list_trash("", None, 1).unwrap();
    assert_eq!(first.len(), 1);
    let second = idx.list_trash("", Some(&first[0].name), 1).unwrap();
    assert_eq!(second.len(), 1);
    assert_ne!(first[0].name, second[0].name);
}

#[test]
fn a_repeated_delete_cannot_drive_a_refcount_negative() {
    let mut idx = index();
    let c = chunk(5, 16);
    idx.apply(0, &commit("gone", 1, 1, &[c])).unwrap();
    idx.apply(1, &delete("gone", 1, Some(1), 5_000)).unwrap();
    idx.apply(2, &delete("gone", 1, Some(1), 6_000)).unwrap();

    let state = idx.chunk_state(&c.hash).unwrap().unwrap();
    assert_eq!(
        state.refcount, 0,
        "only the live-to-deleted transition counts"
    );
    assert_eq!(state.tombstoned_at_unix_ms, Some(5_000));
}

/// The race this closes: a chunk sitting in its grace period gets referenced by
/// a new upload. If the tombstone survived, the collector would delete a live
/// chunk. Taking a reference clears it in the same statement, so there is no
/// window in which both are true.
#[test]
fn taking_a_reference_resurrects_a_tombstoned_chunk() {
    let mut idx = index();
    let shared = chunk(7, 32);

    idx.apply(0, &commit("first", 1, 1, &[shared])).unwrap();
    idx.apply(1, &delete("first", 1, Some(1), 5_000)).unwrap();
    assert_eq!(
        idx.chunk_state(&shared.hash)
            .unwrap()
            .unwrap()
            .tombstoned_at_unix_ms,
        Some(5_000)
    );

    // A different object turns out to contain the same bytes.
    idx.apply(2, &commit("second", 2, 1, &[shared])).unwrap();

    let state = idx.chunk_state(&shared.hash).unwrap().unwrap();
    assert_eq!(state.refcount, 1);
    assert_eq!(
        state.tombstoned_at_unix_ms, None,
        "the tombstone is cleared"
    );

    // And it is no longer collectable at any cutoff.
    let collection = idx.begin_collection(u64::MAX).unwrap();
    assert!(collection.is_empty());
    collection.abort().unwrap();
}

#[test]
fn collection_claims_only_chunks_past_their_grace_period() {
    let mut idx = index();
    let c = chunk(5, 16);
    idx.apply(0, &commit("gone", 1, 1, &[c])).unwrap();
    idx.apply(1, &delete("gone", 1, Some(1), 5_000)).unwrap();
    idx.apply(
        2,
        &Record::ObjectPurge(ObjectPurge {
            object_id: ObjectId([1; 16]),
            name: "gone".to_string(),
            version: 1,
            purged_at_unix_ms: 5_001,
        }),
    )
    .unwrap();

    let early = idx.begin_collection(4_999).unwrap();
    assert!(early.is_empty(), "still inside the grace period");
    early.abort().unwrap();

    let due = idx.begin_collection(5_000).unwrap();
    assert_eq!(due.hashes(), &[c.hash]);
    due.abort().unwrap();
}

#[test]
fn an_aborted_collection_leaves_the_chunks_claimable() {
    let mut idx = index();
    let c = chunk(5, 16);
    idx.apply(0, &commit("gone", 1, 1, &[c])).unwrap();
    idx.apply(1, &delete("gone", 1, Some(1), 5_000)).unwrap();
    idx.apply(
        2,
        &Record::ObjectPurge(ObjectPurge {
            object_id: ObjectId([1; 16]),
            name: "gone".to_string(),
            version: 1,
            purged_at_unix_ms: 5_001,
        }),
    )
    .unwrap();

    idx.begin_collection(u64::MAX).unwrap().abort().unwrap();

    // Nothing was lost: the chunk is still tombstoned and still claimable.
    assert!(idx.chunk_state(&c.hash).unwrap().is_some());
    let again = idx.begin_collection(u64::MAX).unwrap();
    assert_eq!(again.hashes(), &[c.hash]);
    again.abort().unwrap();
}

#[test]
fn a_committed_collection_forgets_the_chunks() {
    let mut idx = index();
    let c = chunk(5, 16);
    idx.apply(0, &commit("gone", 1, 1, &[c])).unwrap();
    idx.apply(1, &delete("gone", 1, Some(1), 5_000)).unwrap();
    idx.apply(
        2,
        &Record::ObjectPurge(ObjectPurge {
            object_id: ObjectId([1; 16]),
            name: "gone".to_string(),
            version: 1,
            purged_at_unix_ms: 5_001,
        }),
    )
    .unwrap();

    let collection = idx.begin_collection(u64::MAX).unwrap();
    assert_eq!(collection.hashes().len(), 1);
    collection.commit().unwrap();

    assert!(idx.chunk_state(&c.hash).unwrap().is_none());
    let empty = idx.begin_collection(u64::MAX).unwrap();
    assert!(empty.is_empty());
    empty.abort().unwrap();
}

#[test]
fn bodies_round_trip_for_both_shapes() {
    let mut idx = index();
    let chunks = vec![chunk(1, 4), chunk(2, 8), chunk(3, 2)];
    idx.apply(0, &commit("big", 1, 1, &chunks)).unwrap();
    idx.apply(1, &inline_commit("small", 2, 1, b"tiny"))
        .unwrap();

    assert_eq!(
        idx.body(&ObjectId([1; 16]), 1).unwrap(),
        Some(Body::Chunked(chunks))
    );
    assert_eq!(
        idx.body(&ObjectId([2; 16]), 1).unwrap(),
        Some(Body::Inline(b"tiny".to_vec()))
    );
    assert_eq!(idx.body(&ObjectId([9; 16]), 1).unwrap(), None);
}

#[test]
fn an_inline_object_takes_no_chunk_references() {
    let mut idx = index();
    idx.apply(0, &inline_commit("small", 1, 1, b"tiny"))
        .unwrap();

    let head = idx.head("small").unwrap().unwrap();
    assert_eq!(head.size, 4);
    assert_eq!(head.content_hash, Blake3::of(b"tiny"));

    let collection = idx.begin_collection(u64::MAX).unwrap();
    assert!(collection.is_empty());
    collection.abort().unwrap();
}

#[test]
fn listing_returns_live_names_under_a_prefix() {
    let mut idx = index();
    idx.apply(0, &commit("photos/a.jpg", 1, 1, &[chunk(1, 4)]))
        .unwrap();
    idx.apply(1, &commit("photos/b.jpg", 2, 1, &[chunk(2, 4)]))
        .unwrap();
    idx.apply(2, &commit("docs/c.txt", 3, 1, &[chunk(3, 4)]))
        .unwrap();

    assert_eq!(
        idx.list("photos/", None, 10).unwrap(),
        vec!["photos/a.jpg", "photos/b.jpg"]
    );
    assert_eq!(idx.list("", None, 10).unwrap().len(), 3);
    assert_eq!(
        idx.list("photos/", Some("photos/a.jpg"), 10).unwrap(),
        vec!["photos/b.jpg"]
    );
    assert_eq!(idx.list("photos/", None, 1).unwrap(), vec!["photos/a.jpg"]);

    // A deleted name leaves the listing.
    idx.apply(3, &delete("photos/a.jpg", 1, None, 9_000))
        .unwrap();
    assert_eq!(idx.list("photos/", None, 10).unwrap(), vec!["photos/b.jpg"]);
}

#[test]
fn config_and_checkpoint_records_are_materialized() {
    let mut idx = index();
    idx.apply(
        0,
        &Record::ConfigSet(ConfigSet {
            key: "quota_bytes".into(),
            value: "500000".into(),
            set_at_unix_ms: 1,
        }),
    )
    .unwrap();
    idx.apply(
        1,
        &Record::Checkpoint(Checkpoint {
            up_to_lsn: 0,
            created_at_unix_ms: 2,
        }),
    )
    .unwrap();

    assert_eq!(
        idx.config("quota_bytes").unwrap().as_deref(),
        Some("500000")
    );
    assert_eq!(idx.checkpoint_lsn().unwrap(), Some(0));
}

/// The delete test from DESIGN.md, at the index level: throw the whole thing
/// away, replay from zero, and end up somewhere indistinguishable.
#[test]
fn replaying_from_zero_reproduces_the_same_state() {
    let history: Vec<(u64, Record)> = vec![
        (0, commit("photos/a.jpg", 1, 1, &[chunk(1, 4), chunk(2, 8)])),
        (1, commit("photos/b.jpg", 2, 1, &[chunk(2, 8)])),
        (2, commit("photos/a.jpg", 1, 2, &[chunk(3, 16)])),
        (3, delete("photos/b.jpg", 2, None, 5_000)),
        (4, inline_commit("notes/hello.txt", 4, 1, b"hello")),
        (
            5,
            Record::ConfigSet(ConfigSet {
                key: "quota_bytes".into(),
                value: "42".into(),
                set_at_unix_ms: 6_000,
            }),
        ),
    ];

    let mut live = index();
    for (lsn, record) in &history {
        live.apply(*lsn, record).unwrap();
    }

    let mut rebuilt = index();
    let applied = rebuilt.apply_all(&history).unwrap();
    assert_eq!(applied, history.len() as u64);

    assert_eq!(
        live.last_applied_lsn().unwrap(),
        rebuilt.last_applied_lsn().unwrap()
    );
    assert_eq!(
        live.list("", None, 100).unwrap(),
        rebuilt.list("", None, 100).unwrap()
    );
    assert_eq!(
        live.head("photos/a.jpg").unwrap(),
        rebuilt.head("photos/a.jpg").unwrap()
    );
    assert_eq!(
        live.head("photos/b.jpg").unwrap(),
        rebuilt.head("photos/b.jpg").unwrap()
    );
    assert_eq!(
        live.config("quota_bytes").unwrap(),
        rebuilt.config("quota_bytes").unwrap()
    );

    for seed in [1u8, 2, 3] {
        let hash = Blake3::from_bytes([seed; 32]);
        assert_eq!(
            live.chunk_state(&hash).unwrap(),
            rebuilt.chunk_state(&hash).unwrap(),
            "refcounts must match for chunk {seed}"
        );
    }
}

#[test]
fn replaying_a_prefix_that_was_already_applied_is_a_no_op() {
    let history: Vec<(u64, Record)> = vec![
        (0, commit("a", 1, 1, &[chunk(1, 4)])),
        (1, commit("b", 2, 1, &[chunk(1, 4)])),
        (2, commit("c", 3, 1, &[chunk(1, 4)])),
    ];

    let mut idx = index();
    idx.apply_all(&history[..2]).unwrap();

    // Recovery hands back the whole journal again, overlapping what is applied.
    let applied = idx.apply_all(&history).unwrap();
    assert_eq!(applied, 1, "only the unseen record lands");

    let state = idx.chunk_state(&chunk(1, 4).hash).unwrap().unwrap();
    assert_eq!(
        state.refcount, 3,
        "one reference per object, not per replay"
    );
}

#[test]
fn sessions_are_node_local_and_sweepable() {
    let mut idx = index();
    idx.create_session("sess-a", "photos/a.jpg", 1_000).unwrap();
    idx.create_session("sess-b", "photos/b.jpg", 2_000).unwrap();
    idx.touch_session("sess-a", 4096, 3_000).unwrap();

    let a = idx.session("sess-a").unwrap().unwrap();
    assert_eq!(a.bytes, 4096);
    assert_eq!(a.updated_at_unix_ms, 3_000);
    assert_eq!(idx.sessions().unwrap().len(), 2);

    // The boot sweep drops sessions idle past the TTL.
    let stale = idx.sessions_idle_since(2_500).unwrap();
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].session_id, "sess-b");

    assert!(idx.drop_session("sess-b").unwrap());
    assert!(!idx.drop_session("sess-b").unwrap());
    assert_eq!(idx.sessions().unwrap().len(), 1);

    // Sessions are not journal state: nothing about them moved the cursor.
    assert_eq!(idx.last_applied_lsn().unwrap(), None);
}

#[test]
fn an_index_belonging_to_another_node_is_refused() {
    let mut idx = index();
    idx.bind_node(NodeId::from_bytes([1; 16])).unwrap();
    idx.bind_node(NodeId::from_bytes([1; 16])).unwrap();

    assert!(matches!(
        idx.bind_node(NodeId::from_bytes([2; 16])),
        Err(Error::ForeignIndex { .. })
    ));
}

#[test]
fn the_database_passes_its_own_integrity_check() {
    let mut idx = index();
    idx.apply(0, &commit("a", 1, 1, &[chunk(1, 4)])).unwrap();
    assert_eq!(idx.integrity_check(true).unwrap(), "ok");
    assert_eq!(idx.integrity_check(false).unwrap(), "ok");
}

#[test]
fn a_record_that_does_not_follow_the_cursor_is_refused() {
    let mut idx = index();
    idx.apply(0, &inline_commit("a", 1, 1, b"a")).unwrap();

    // Applying lsn 2 would move the cursor past lsn 1, and no later replay
    // would ever revisit it.
    let err = idx.apply(2, &inline_commit("c", 3, 1, b"c")).unwrap_err();
    assert!(
        matches!(err, Error::IndexGap { cursor: 0, lsn: 2 }),
        "{err:?}"
    );
    assert_eq!(idx.last_applied_lsn().unwrap(), Some(0));
    assert!(idx.head("c").unwrap().is_none());

    // The cursor stayed put, so the missing record still applies in order.
    idx.apply(1, &inline_commit("b", 2, 1, b"b")).unwrap();
    idx.apply(2, &inline_commit("c", 3, 1, b"c")).unwrap();

    // Optional records this build ignores advance the cursor by the same rule.
    let err = idx.apply_entries(&[(4, None)]).unwrap_err();
    assert!(
        matches!(err, Error::IndexGap { cursor: 2, lsn: 4 }),
        "{err:?}"
    );
    idx.apply_entries(&[(3, None)]).unwrap();
    assert_eq!(idx.resume_from().unwrap(), 4);
}

#[test]
fn a_fresh_index_starts_wherever_the_retained_journal_starts() {
    // Compaction may have dropped the oldest segments, so a rebuild's first
    // record can be anywhere.
    let mut idx = index();
    idx.apply(40, &inline_commit("a", 1, 1, b"a")).unwrap();
    assert_eq!(idx.resume_from().unwrap(), 41);
}

#[test]
fn a_durability_barrier_reports_the_cursor_and_stores_nothing() {
    let mut idx = index();
    assert_eq!(idx.sync_durable().unwrap(), None);
    idx.apply(0, &inline_commit("a", 1, 1, b"a")).unwrap();
    assert_eq!(idx.sync_durable().unwrap(), Some(0));
    assert_eq!(idx.resume_from().unwrap(), 1);
}
