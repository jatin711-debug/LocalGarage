//! End-to-end engine tests.
//!
//! These exercise the whole write path against a real data directory, and they
//! are where the DESIGN.md delete test finally becomes executable: throw away
//! the index and staging, reopen, and lose nothing but in-flight uploads.

use std::path::Path;
use std::time::Duration;

use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig, OLD_VERSION_RETENTION, TRASH_RETENTION};
use lg_core::index::ListCursor;
use lg_core::journal::{self, INLINE_MAX};
use lg_core::{Blake3, Error};

type TestEngine = Engine<PlatformDurability, lg_core::chunk::FixedChunker>;

/// Floors disabled and no grace period, so tests exercise behaviour rather than
/// waiting on clocks or the size of the developer disk.
fn config() -> EngineConfig {
    EngineConfig {
        gc_grace: Duration::ZERO,
        free_bytes_floor: 0,
        free_fraction_floor: 0.0,
        ..EngineConfig::default()
    }
}

fn open(root: &Path) -> TestEngine {
    Engine::open(root, PlatformDurability, config()).unwrap().0
}

fn fresh() -> (tempfile::TempDir, TestEngine) {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    let engine = open(tmp.path());
    (tmp, engine)
}

/// Comfortably past the inline threshold, so the object reaches the blob store.
fn big(seed: u8) -> Vec<u8> {
    (0..(INLINE_MAX as u32 * 2))
        .map(|i| i as u8 ^ seed)
        .collect()
}

fn read(engine: &TestEngine, name: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    engine.get(name, &mut out).unwrap().map(|_| out)
}

fn wipe_index(root: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let path = root.join(format!("index.db{suffix}"));
        let _ = std::fs::remove_file(path);
    }
}

// ---- lifecycle ----

#[test]
fn an_uninitialized_directory_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let result = Engine::open(tmp.path(), PlatformDurability, config());
    assert!(matches!(result, Err(Error::NotInitialized { .. })));
}

#[test]
fn initializing_twice_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    assert!(matches!(
        init(tmp.path()),
        Err(Error::AlreadyInitialized { .. })
    ));
}

#[test]
fn the_node_identity_survives_a_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let minted = init(tmp.path()).unwrap();

    let first = open(tmp.path());
    assert_eq!(first.node_id(), minted);
    drop(first);

    assert_eq!(open(tmp.path()).node_id(), minted);
}

/// Two daemons sharing a data directory is a guaranteed corruption bug, so it is
/// made impossible rather than discouraged.
#[test]
fn a_second_engine_cannot_open_the_same_directory() {
    let (tmp, held) = fresh();

    let second = Engine::open(tmp.path(), PlatformDurability, config());
    assert!(matches!(second, Err(Error::DataDirLocked { .. })));

    // Releasing the first hands the directory over.
    drop(held);
    assert!(Engine::open(tmp.path(), PlatformDurability, config()).is_ok());
}

// ---- write and read ----

#[test]
fn an_object_round_trips() {
    let (_tmp, mut engine) = fresh();
    let data = big(1);

    let committed = engine.put("photos/a.jpg", &data[..]).unwrap();
    assert_eq!(committed.version, 1);
    assert_eq!(committed.size, data.len() as u64);
    assert_eq!(committed.content_hash, Blake3::of(&data));
    assert!(!committed.deduplicated);

    assert_eq!(read(&engine, "photos/a.jpg").as_deref(), Some(&data[..]));
    assert_eq!(read(&engine, "photos/missing.jpg"), None);
}

#[test]
fn a_small_object_never_reaches_the_blob_store() {
    let (tmp, mut engine) = fresh();
    engine.put("note.txt", &b"hello"[..]).unwrap();

    assert_eq!(read(&engine, "note.txt").as_deref(), Some(&b"hello"[..]));

    let blobs = std::fs::read_dir(tmp.path().join("blobs")).unwrap().count();
    assert_eq!(blobs, 0, "inline objects add no blobs");
}

#[test]
fn overwriting_creates_a_new_version_under_the_same_object_id() {
    let (_tmp, mut engine) = fresh();

    let first = engine.put("doc", &big(1)[..]).unwrap();
    let second = engine.put("doc", &big(2)[..]).unwrap();

    assert_eq!(first.object_id, second.object_id, "identity is stable");
    assert_eq!(second.version, 2);
    assert_eq!(read(&engine, "doc").as_deref(), Some(&big(2)[..]));
    assert_eq!(engine.versions("doc").unwrap().len(), 2);
}

#[test]
fn identical_content_written_twice_deduplicates() {
    let (_tmp, mut engine) = fresh();
    let data = big(3);

    let first = engine.put("a", &data[..]).unwrap();
    let second = engine.put("b", &data[..]).unwrap();

    assert!(!first.deduplicated);
    assert!(second.deduplicated, "the second write added no bytes");
    assert_eq!(first.content_hash, second.content_hash);
    assert_eq!(read(&engine, "b").as_deref(), Some(&data[..]));
}

#[test]
fn deleting_hides_the_object_but_keeps_its_history() {
    let (_tmp, mut engine) = fresh();
    engine.put("doomed", &big(4)[..]).unwrap();

    assert!(engine.delete("doomed").unwrap());
    assert_eq!(read(&engine, "doomed"), None);
    assert!(engine.head("doomed").unwrap().is_none());
    assert_eq!(engine.versions("doomed").unwrap().len(), 1);

    assert!(
        !engine.delete("doomed").unwrap(),
        "deleting again is a no-op"
    );
}

#[test]
fn a_name_rewritten_after_deletion_keeps_its_object_identity() {
    let (_tmp, mut engine) = fresh();

    let first = engine.put("recycled", &big(5)[..]).unwrap();
    engine.delete("recycled").unwrap();
    let second = engine.put("recycled", &big(6)[..]).unwrap();

    assert_eq!(first.object_id, second.object_id);
    assert_eq!(second.version, 2, "version history continues");
}

#[test]
fn listing_walks_live_names_under_a_prefix() {
    let (_tmp, mut engine) = fresh();
    engine.put("photos/a.jpg", &b"a"[..]).unwrap();
    engine.put("photos/b.jpg", &b"b"[..]).unwrap();
    engine.put("docs/c.txt", &b"c"[..]).unwrap();

    assert_eq!(
        engine.list("photos/", None, 10).unwrap(),
        vec!["photos/a.jpg", "photos/b.jpg"]
    );

    engine.delete("photos/a.jpg").unwrap();
    assert_eq!(
        engine.list("photos/", None, 10).unwrap(),
        vec!["photos/b.jpg"]
    );
}

// ---- recovery ----

#[test]
fn a_clean_reopen_replays_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    {
        let mut engine = open(tmp.path());
        engine.put("a", &big(1)[..]).unwrap();
    }

    let (engine, recovery) = Engine::open(tmp.path(), PlatformDurability, config()).unwrap();
    assert_eq!(recovery.records_applied, 0, "the index was already current");
    assert!(!recovery.was_dirty());
    assert_eq!(read(&engine, "a").as_deref(), Some(&big(1)[..]));
}

/// The DESIGN.md delete test, end to end. Throw away the index and staging,
/// reopen, lose nothing.
#[test]
fn discarding_the_index_and_staging_loses_nothing_durable() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();

    let (before_a, before_b, before_list) = {
        let mut engine = open(tmp.path());
        engine.put("photos/a.jpg", &big(1)[..]).unwrap();
        engine.put("photos/b.jpg", &big(2)[..]).unwrap();
        engine.put("photos/a.jpg", &big(3)[..]).unwrap();
        engine.put("notes/tiny.txt", &b"inline!"[..]).unwrap();
        engine.put("doomed", &big(4)[..]).unwrap();
        engine.delete("doomed").unwrap();
        (
            engine.head("photos/a.jpg").unwrap(),
            engine.head("photos/b.jpg").unwrap(),
            engine.list("", None, 100).unwrap(),
        )
    };

    wipe_index(tmp.path());
    let _ = std::fs::remove_dir_all(tmp.path().join("staging"));

    let (engine, recovery) = Engine::open(tmp.path(), PlatformDurability, config()).unwrap();

    assert!(
        recovery.records_applied > 0,
        "the whole journal was replayed"
    );
    assert_eq!(engine.head("photos/a.jpg").unwrap(), before_a);
    assert_eq!(engine.head("photos/b.jpg").unwrap(), before_b);
    assert_eq!(engine.list("", None, 100).unwrap(), before_list);

    assert_eq!(read(&engine, "photos/a.jpg").as_deref(), Some(&big(3)[..]));
    assert_eq!(read(&engine, "photos/b.jpg").as_deref(), Some(&big(2)[..]));
    assert_eq!(
        read(&engine, "notes/tiny.txt").as_deref(),
        Some(&b"inline!"[..])
    );
    assert_eq!(read(&engine, "doomed"), None, "the delete survived too");
}

/// A crash while the journal was open leaves a torn tail. Everything
/// acknowledged before it must survive; nothing after it may appear.
#[test]
fn a_torn_journal_tail_is_repaired_on_open() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    {
        let mut engine = open(tmp.path());
        engine.put("survivor", &big(1)[..]).unwrap();
        engine.put("also-survivor", &b"small"[..]).unwrap();
    }

    // Simulate the tail of a write that never finished.
    let segment = journal::list_segments(&tmp.path().join("journal"))
        .unwrap()
        .pop()
        .unwrap()
        .path;
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&segment)
            .unwrap();
        file.write_all(&[0xff, 0x13, 0x00, 0x00, 0x7f]).unwrap();
    }

    wipe_index(tmp.path());
    let (engine, recovery) = Engine::open(tmp.path(), PlatformDurability, config()).unwrap();

    assert!(recovery.journal.truncation.is_some(), "the tear was found");
    assert!(recovery.was_dirty());
    assert_eq!(read(&engine, "survivor").as_deref(), Some(&big(1)[..]));
    assert_eq!(
        read(&engine, "also-survivor").as_deref(),
        Some(&b"small"[..])
    );
}

#[test]
fn staging_left_behind_by_a_crash_is_swept_on_open() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    {
        let mut engine = open(tmp.path());
        engine.put("a", &big(1)[..]).unwrap();
    }

    // A session directory that no session row claims: exactly what a crash
    // mid-upload leaves behind.
    let orphan = tmp.path().join("staging").join("abandoned-session");
    std::fs::create_dir_all(&orphan).unwrap();
    std::fs::write(orphan.join("00000000"), b"half an upload").unwrap();

    let (engine, recovery) = Engine::open(tmp.path(), PlatformDurability, config()).unwrap();
    assert_eq!(recovery.staging_swept, 1);
    assert!(!orphan.exists(), "orphan staging is removed");
    assert_eq!(read(&engine, "a").as_deref(), Some(&big(1)[..]));
}

// ---- idempotency ----

#[test]
fn an_idempotent_retry_returns_the_original_result() {
    let (_tmp, mut engine) = fresh();
    let data = big(7);

    let first = engine.put_idempotent("doc", "token-1", &data[..]).unwrap();
    let retry = engine.put_idempotent("doc", "token-1", &data[..]).unwrap();

    assert_eq!(first.object_id, retry.object_id);
    assert_eq!(first.version, retry.version);
    assert_eq!(first.lsn, retry.lsn, "no second commit was written");
    assert_eq!(engine.versions("doc").unwrap().len(), 1);
}

/// The token rides in the commit record rather than a node-local table, so a
/// rebuilt index still recognises the retry.
#[test]
fn idempotency_survives_an_index_rebuild() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();

    let first = {
        let mut engine = open(tmp.path());
        engine
            .put_idempotent("doc", "token-1", &big(8)[..])
            .unwrap()
    };

    wipe_index(tmp.path());
    let mut engine = open(tmp.path());

    let retry = engine
        .put_idempotent("doc", "token-1", &big(8)[..])
        .unwrap();
    assert_eq!(retry.lsn, first.lsn);
    assert_eq!(engine.versions("doc").unwrap().len(), 1);
}

#[test]
fn a_caller_may_not_set_the_reserved_meta_key() {
    let (_tmp, mut engine) = fresh();
    let result = engine.put_with(
        "doc",
        &b"x"[..],
        vec![("lg:idempotency-key".into(), "forged".into())],
        None,
    );
    assert!(matches!(result, Err(Error::ReservedMetaKey { .. })));
}

// ---- maintenance ----

#[test]
fn orphan_discovery_observes_grace_and_protects_active_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    let mut cfg = config();
    cfg.gc_grace = Duration::from_millis(100);
    let (mut engine, _) = Engine::open(tmp.path(), PlatformDurability, cfg).unwrap();
    let session = engine.create_upload_session("in-flight").unwrap();
    let data = big(31);
    let (hash, _) = engine.stage_upload_chunk(&session, 0, &data[..]).unwrap();
    assert_eq!(engine.collect_garbage(1000).unwrap().chunks_claimed, 0);
    assert_eq!(engine.collect_garbage(u64::MAX).unwrap().chunks_claimed, 0);
    engine.commit_upload_session(&session, Vec::new()).unwrap();
    assert_eq!(read(&engine, "in-flight").as_deref(), Some(&data[..]));
    assert!(engine.verify_blob(&hash).unwrap());

    let aborted = engine.create_upload_session("aborted").unwrap();
    let (orphan, _) = engine
        .stage_upload_chunk(&aborted, 0, &big(32)[..])
        .unwrap();
    engine.abort_upload_session(&aborted).unwrap();
    let blobs = lg_core::blob::BlobStore::open(
        &tmp.path().join("blobs"),
        &tmp.path().join("staging"),
        PlatformDurability,
    )
    .unwrap();
    let path = blobs.path_for(&orphan);
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_times(
        std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH + Duration::from_millis(3000)),
    )
    .unwrap();
    drop(file);
    let modified = std::fs::metadata(&path)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert_eq!(engine.collect_garbage(modified).unwrap().blobs_removed, 0);
    assert_eq!(
        engine.collect_garbage(modified + 99).unwrap().blobs_removed,
        0
    );
    assert!(engine.verify_blob(&orphan).unwrap());
    assert!(
        engine.index().chunk_state(&orphan).unwrap().is_none(),
        "orphan discovery must not invent journal-derived rows"
    );
    assert_eq!(
        engine
            .collect_garbage(modified + 100)
            .unwrap()
            .blobs_removed,
        1
    );
    assert!(!engine.verify_blob(&orphan).unwrap());
    assert_eq!(read(&engine, "in-flight").as_deref(), Some(&data[..]));
}

#[test]
fn retained_trash_is_recoverable_even_after_gc_grace_expires() {
    let (_tmp, mut engine) = fresh();
    let data = big(33);
    engine.put("recoverable", &data[..]).unwrap();
    engine.delete("recoverable").unwrap();
    assert_eq!(engine.collect_garbage(u64::MAX).unwrap().chunks_claimed, 0);
    assert!(engine.restore_with_lsn("recoverable").unwrap().is_some());
    assert_eq!(read(&engine, "recoverable").as_deref(), Some(&data[..]));
    engine.delete("recoverable").unwrap();
    engine.purge_with_lsn("recoverable").unwrap();
    assert_eq!(engine.collect_garbage(u64::MAX).unwrap().blobs_removed, 1);
}

#[test]
fn abandoned_blobs_are_reclaimed_after_index_and_staging_are_deleted() {
    let (tmp, mut engine) = fresh();
    let data = big(34);
    engine.put("acknowledged", &data[..]).unwrap();
    let session = engine.create_upload_session("abandoned").unwrap();
    let (orphan, _) = engine
        .stage_upload_chunk(&session, 0, &big(35)[..])
        .unwrap();
    drop(engine);
    wipe_index(tmp.path());
    std::fs::remove_dir_all(tmp.path().join("staging")).unwrap();
    let mut engine = open(tmp.path());
    assert_eq!(engine.collect_garbage(u64::MAX).unwrap().blobs_removed, 1);
    assert!(!engine.verify_blob(&orphan).unwrap());
    assert_eq!(read(&engine, "acknowledged").as_deref(), Some(&data[..]));
}

#[test]
fn collection_refuses_an_index_behind_durable_journal_history() {
    let (tmp, mut engine) = fresh();
    let data = big(40);
    engine.put("acknowledged", &data[..]).unwrap();
    // Model a missing application after the durable journal commit. Without
    // the cursor guard, discovery could mistake acknowledged bytes for orphans.
    let conn = rusqlite::Connection::open(tmp.path().join("index.db")).unwrap();
    conn.execute_batch("DELETE FROM chunk_refs; DELETE FROM meta WHERE key = 'last_applied_lsn';")
        .unwrap();
    drop(conn);
    assert!(matches!(
        engine.collect_garbage(u64::MAX),
        Err(Error::IndexStale { .. })
    ));
    drop(engine);
    wipe_index(tmp.path());
    assert_eq!(
        read(&open(tmp.path()), "acknowledged").as_deref(),
        Some(&data[..])
    );
}

#[test]
fn drop_quota_cap_is_authoritative_before_the_commit_point() {
    let (tmp, mut engine) = fresh();
    engine
        .put_with_quota_limit("accepted", &big(36)[..], "drop", Some(8192))
        .unwrap();
    assert!(matches!(
        engine.put_with_quota_limit("rejected", &big(37)[..], "drop", Some(8192)),
        Err(Error::ObjectTooLarge { .. })
    ));
    assert!(engine.head("rejected").unwrap().is_none());
    let next_lsn = engine.next_lsn();
    let conn = rusqlite::Connection::open(tmp.path().join("index.db")).unwrap();
    conn.execute("DELETE FROM meta WHERE key = 'last_applied_lsn'", [])
        .unwrap();
    drop(conn);
    assert!(matches!(
        engine.put_with_quota_limit("stale", &b"x"[..], "drop", Some(8192)),
        Err(Error::IndexStale { .. })
    ));
    assert_eq!(
        engine.next_lsn(),
        next_lsn,
        "stale quota admission must not append a record"
    );
    drop(engine);
    wipe_index(tmp.path());
    let engine = open(tmp.path());
    assert_eq!(engine.quota_usage("drop").unwrap(), big(36).len() as u64);
    assert!(engine.head("rejected").unwrap().is_none());
    assert!(engine.head("stale").unwrap().is_none());
}

#[test]
fn scoped_idempotency_survives_rebuild_and_legacy_keys_stay_name_bound() {
    let (tmp, mut engine) = fresh();
    let first = engine
        .put_idempotent("users/alice/doc", "same", &big(38)[..])
        .unwrap();
    let second = engine
        .put_idempotent("users/bob/doc", "same", &big(39)[..])
        .unwrap();
    assert_ne!(first.object_id, second.object_id);
    // Simulate an older journal record carrying an unscoped retry key.
    let (_, record) = engine.read_records_from(first.lsn, 1).unwrap().remove(0);
    let journal::Record::ObjectCommit(mut commit) = record else {
        panic!("expected object commit")
    };
    commit.name = "legacy".to_string();
    commit.object_id = journal::ObjectId([88; 16]);
    commit.user_meta = vec![("lg:idempotency-key".to_string(), "legacy-key".to_string())];
    let lsn = engine
        .commit_batch(&[journal::Record::ObjectCommit(commit)])
        .unwrap()[0];
    drop(engine);
    wipe_index(tmp.path());
    let mut engine = open(tmp.path());
    assert_eq!(
        engine
            .put_idempotent("users/alice/doc", "same", &b"ignored"[..])
            .unwrap()
            .lsn,
        first.lsn
    );
    assert_eq!(
        engine
            .put_idempotent("users/bob/doc", "same", &b"ignored"[..])
            .unwrap()
            .lsn,
        second.lsn
    );
    assert_eq!(
        engine
            .put_idempotent("legacy", "legacy-key", &b"ignored"[..])
            .unwrap()
            .lsn,
        lsn
    );
    assert!(engine
        .idempotent_commit("other", "legacy-key")
        .unwrap()
        .is_none());
}

#[test]
fn collection_reclaims_chunks_once_nothing_references_them() {
    let (tmp, mut engine) = fresh();
    engine.put("doomed", &big(9)[..]).unwrap();

    let blob_dirs = |root: &Path| std::fs::read_dir(root.join("blobs")).unwrap().count();
    assert!(blob_dirs(tmp.path()) > 0);

    // Nothing to collect while the object is live, however far past the grace
    // period we look.
    let idle = engine.collect_garbage(u64::MAX).unwrap();
    assert_eq!(idle.chunks_claimed, 0);

    engine.delete("doomed").unwrap();
    engine.purge_with_lsn("doomed").unwrap();
    let stats = engine.collect_garbage(u64::MAX).unwrap();

    assert_eq!(stats.chunks_claimed, 1);
    assert_eq!(stats.blobs_removed, 1);
    assert_eq!(stats.blobs_absent, 0);
    assert_eq!(engine.scrub().unwrap().blobs_checked, 0);
}

/// The race that eats data in content-addressed stores: a chunk in its grace
/// period gets referenced again before the collector runs.
#[test]
fn collection_never_removes_a_chunk_that_was_referenced_again() {
    let (_tmp, mut engine) = fresh();
    let data = big(10);

    engine.put("first", &data[..]).unwrap();
    engine.delete("first").unwrap();
    engine.purge_with_lsn("first").unwrap();

    // Same bytes arrive under a new name while the chunk is tombstoned.
    let revived = engine.put("second", &data[..]).unwrap();
    assert!(revived.deduplicated, "the chunk was still on disk");

    let stats = engine.collect_garbage(u64::MAX).unwrap();
    assert_eq!(
        stats.chunks_claimed, 0,
        "the reference cleared the tombstone"
    );
    assert_eq!(read(&engine, "second").as_deref(), Some(&data[..]));
}

#[test]
fn trash_restore_and_expiry_survive_index_rebuild() {
    let (tmp, mut engine) = fresh();
    let data = big(42);
    engine.put("recover-me", &data[..]).unwrap();
    engine.delete("recover-me").unwrap();

    let trash = engine.reader().list_trash("", None, 10).unwrap();
    assert_eq!(trash.len(), 1);
    assert!(trash[0].deleted_at_unix_ms.is_some());

    engine.restore_with_lsn("recover-me").unwrap().unwrap();
    assert_eq!(read(&engine, "recover-me").as_deref(), Some(&data[..]));

    engine.delete("recover-me").unwrap();
    let deleted_at = engine
        .versions("recover-me")
        .unwrap()
        .iter()
        .find_map(|version| version.deleted_at_unix_ms)
        .unwrap();
    let expiry = deleted_at + TRASH_RETENTION.as_millis() as u64;
    engine.purge_expired_with_lsn(expiry).unwrap().unwrap();
    assert!(engine.versions("recover-me").unwrap().is_empty());

    drop(engine);
    let rebuilt = open(tmp.path());
    assert!(rebuilt.versions("recover-me").unwrap().is_empty());
}

#[test]
fn a_scrub_finds_a_damaged_blob_and_names_it() {
    let (tmp, mut engine) = fresh();
    engine.put("target", &big(11)[..]).unwrap();

    let clean = engine.scrub().unwrap();
    assert!(clean.is_clean());
    assert_eq!(clean.blobs_checked, 1);
    assert!(clean.strays.is_empty());

    // Corrupt the stored bytes underneath the engine.
    let head = engine.head("target").unwrap().unwrap();
    let journal::Body::Chunked(chunks) = engine
        .index()
        .body(&head.object_id, head.version)
        .unwrap()
        .unwrap()
    else {
        panic!("expected a chunked body");
    };
    let path = tmp
        .path()
        .join("blobs")
        .join(&chunks[0].hash.to_hex()[0..2])
        .join(&chunks[0].hash.to_hex()[2..4])
        .join(chunks[0].hash.to_hex());
    std::fs::write(&path, b"not the original bytes").unwrap();

    let damaged = engine.scrub().unwrap();
    assert!(!damaged.is_clean());
    assert_eq!(damaged.corrupt, vec![chunks[0].hash]);

    // And the read path refuses to serve it rather than returning short.
    let mut out = Vec::new();
    assert!(matches!(
        engine.get("target", &mut out),
        Err(Error::BlobCorrupt { .. })
    ));
}

#[test]
fn a_batch_commit_assigns_contiguous_lsns() {
    let (_tmp, mut engine) = fresh();
    let start = engine.next_lsn();

    let records: Vec<_> = (0..4)
        .map(|i| {
            lg_core::journal::Record::Annotation(lg_core::journal::Annotation {
                text: format!("note {i}"),
            })
        })
        .collect();

    let lsns = engine.commit_batch(&records).unwrap();
    assert_eq!(lsns, vec![start, start + 1, start + 2, start + 3]);
    assert_eq!(engine.next_lsn(), start + 4);

    assert!(engine.commit_batch(&[]).unwrap().is_empty());
}

#[test]
fn writes_are_refused_when_the_volume_is_too_full() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();

    let greedy = EngineConfig {
        free_bytes_floor: u64::MAX,
        ..config()
    };
    let (mut engine, _) = Engine::open(tmp.path(), PlatformDurability, greedy).unwrap();

    assert!(matches!(
        engine.put("doc", &b"x"[..]),
        Err(Error::OutOfSpace { .. })
    ));
}

#[test]
fn resumable_upload_session_stages_and_commits() {
    let (_tmp, mut engine) = fresh();
    let chunk0 = vec![1u8; 100_000];
    let chunk1 = vec![2u8; 100_000];

    let session_id = engine.create_upload_session("multipart.bin").unwrap();
    assert_eq!(engine.sessions().unwrap().len(), 1);

    let (hash0, len0) = engine
        .stage_upload_chunk(&session_id, 0, &chunk0[..])
        .unwrap();
    assert_eq!(len0, 100_000);
    assert_eq!(hash0, lg_core::Blake3::of(&chunk0));

    let (hash1, len1) = engine
        .stage_upload_chunk(&session_id, 1, &chunk1[..])
        .unwrap();
    assert_eq!(len1, 100_000);
    assert_eq!(hash1, lg_core::Blake3::of(&chunk1));

    let sess = engine.session(&session_id).unwrap().unwrap();
    assert_eq!(sess.bytes, 200_000);

    let committed = engine
        .commit_upload_session(&session_id, Vec::new())
        .unwrap();
    assert_eq!(committed.name, "multipart.bin");
    assert_eq!(committed.size, 200_000);
    assert_eq!(engine.sessions().unwrap().len(), 0);

    let mut combined = chunk0;
    combined.extend_from_slice(&chunk1);
    assert_eq!(committed.content_hash, lg_core::Blake3::of(&combined));

    let mut read_back = Vec::new();
    engine.get("multipart.bin", &mut read_back).unwrap();
    assert_eq!(read_back, combined);
}

#[test]
fn encrypted_resumable_chunks_store_ciphertext_but_commit_plaintext_metadata() {
    let (tmp, mut engine) = fresh();
    let crypto = lg_core::CryptoSuite::new(
        lg_core::MasterKey::from_passphrase("session-passphrase", None).unwrap(),
    );
    engine.set_crypto(Some(crypto.clone()));

    let first = vec![7u8; 32_000];
    let second = vec![8u8; 18_000];
    let session_id = engine
        .create_upload_session("encrypted-session.bin")
        .unwrap();
    let (_, first_len) = engine
        .stage_upload_chunk(&session_id, 0, &first[..])
        .unwrap();
    assert_eq!(
        first_len,
        first.len() as u32 + lg_core::crypto::CRYPTO_OVERHEAD as u32
    );
    engine
        .stage_upload_chunk(&session_id, 1, &second[..])
        .unwrap();

    let committed = engine
        .commit_upload_session(&session_id, Vec::new())
        .unwrap();
    assert_eq!(committed.size, (first.len() + second.len()) as u64);
    let mut expected = first.clone();
    expected.extend_from_slice(&second);
    assert_eq!(committed.content_hash, lg_core::Blake3::of(&expected));

    drop(engine);
    let mut reopened = open(tmp.path());
    reopened.set_crypto(Some(crypto));
    let mut actual = Vec::new();
    reopened.get("encrypted-session.bin", &mut actual).unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn durable_quota_usage_survives_restart_and_index_rebuild() {
    let (tmp, mut engine) = fresh();
    let first = big(31);
    let second = b"short upload".to_vec();
    let first_len = first.len() as u64;
    let second_len = second.len() as u64;
    engine
        .put_with_quota("drop/one", &first[..], "drop-token")
        .unwrap();
    engine
        .put_with_quota("drop/two", &second[..], "drop-token")
        .unwrap();
    assert_eq!(
        engine.quota_usage("drop-token").unwrap(),
        first_len + second_len
    );
    drop(engine);

    let reopened = open(tmp.path());
    assert_eq!(
        reopened.quota_usage("drop-token").unwrap(),
        first_len + second_len
    );
    drop(reopened);
    wipe_index(tmp.path());
    let rebuilt = open(tmp.path());
    assert_eq!(
        rebuilt.quota_usage("drop-token").unwrap(),
        first_len + second_len
    );
}

#[test]
fn get_range_reads_exact_subranges_for_inline_and_chunked() {
    let (_tmp, mut engine) = fresh();

    // 1. Inline object
    let inline_data = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    engine.put("inline.txt", &inline_data[..]).unwrap();

    let mut buf = Vec::new();
    let count = engine
        .get_range("inline.txt", 5, 14, &mut buf)
        .unwrap()
        .unwrap();
    assert_eq!(count, 10);
    assert_eq!(buf, b"56789ABCDE");

    // 2. Chunked object
    let chunked_data = big(42);
    engine.put("big.bin", &chunked_data[..]).unwrap();

    let mut buf2 = Vec::new();
    let count2 = engine
        .get_range("big.bin", 1000, 2999, &mut buf2)
        .unwrap()
        .unwrap();
    assert_eq!(count2, 2000);
    assert_eq!(buf2, &chunked_data[1000..3000]);
}

#[test]
fn rebuild_index_reconstructs_view_deterministically() {
    let (tmp, mut engine) = fresh();

    engine.put("a.txt", &b"apple"[..]).unwrap();
    engine.put("b.txt", &b"banana"[..]).unwrap();
    engine.put("c.txt", &big(1)[..]).unwrap();
    engine.delete("a.txt").unwrap();
    engine.set_config("test_key", "test_value").unwrap();

    drop(engine);

    // Rebuild index
    let (rebuilt, report) =
        Engine::rebuild_index(tmp.path(), PlatformDurability, config()).unwrap();
    assert!(report.records_applied > 0);

    // Assert state
    assert_eq!(read(&rebuilt, "a.txt"), None);
    assert_eq!(read(&rebuilt, "b.txt"), Some(b"banana".to_vec()));
    assert_eq!(read(&rebuilt, "c.txt"), Some(big(1)));
    assert_eq!(
        rebuilt.index().config("test_key").unwrap().as_deref(),
        Some("test_value")
    );
}

#[test]
fn compaction_copies_live_records_and_reclaims_segments() {
    let (tmp, mut engine) = fresh();

    engine.put("obj1.txt", &b"first object"[..]).unwrap();
    engine.roll_journal().unwrap();

    engine.put("obj2.txt", &b"second object"[..]).unwrap();
    engine.delete("obj1.txt").unwrap();
    engine.roll_journal().unwrap();

    engine.put("obj3.txt", &b"third object"[..]).unwrap();

    // Compacting with older_than_ms = 0 considers all rolled segments
    let stats = engine.compact(0).unwrap();
    assert!(stats.segments_compacted >= 1);
    assert!(stats.records_copied >= 1);
    assert!(stats.bytes_reclaimed > 0);

    // Live objects survive and deleted objects remain absent
    assert_eq!(read(&engine, "obj1.txt"), None);
    assert_eq!(read(&engine, "obj2.txt"), Some(b"second object".to_vec()));
    assert_eq!(read(&engine, "obj3.txt"), Some(b"third object".to_vec()));

    // Survives node restart
    drop(engine);
    let reopened = open(tmp.path());
    assert_eq!(read(&reopened, "obj1.txt"), None);
    assert_eq!(read(&reopened, "obj2.txt"), Some(b"second object".to_vec()));
    assert_eq!(read(&reopened, "obj3.txt"), Some(b"third object".to_vec()));
}

/// Make every future index materialization of an object version fail, from
/// outside the engine, so the journal fsync succeeds and the index apply
/// behind it does not.
fn break_index_version_inserts(root: &Path) {
    let conn = rusqlite::Connection::open(root.join("index.db")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER lg_test_fail_version_insert BEFORE INSERT ON object_versions
         BEGIN SELECT RAISE(ABORT, 'injected index failure'); END;",
    )
    .unwrap();
}

fn repair_index_version_inserts(root: &Path) {
    let conn = rusqlite::Connection::open(root.join("index.db")).unwrap();
    conn.execute_batch("DROP TRIGGER lg_test_fail_version_insert;")
        .unwrap();
}

#[test]
fn compaction_refuses_a_stale_index_and_keeps_the_durable_commit() {
    let (tmp, mut engine) = fresh();
    engine.put("before.txt", &b"indexed normally"[..]).unwrap();

    // The commit point passes, then materialization fails. The object is
    // committed even though this call reports an error.
    break_index_version_inserts(tmp.path());
    let err = engine
        .put("durable.txt", &b"journaled but not indexed"[..])
        .unwrap_err();
    assert!(
        matches!(err, Error::IndexBehind { .. }),
        "unexpected error: {err:?}"
    );

    // Put the unindexed commit in a closed segment so compaction would
    // otherwise consider it. While the index still cannot take the record,
    // compaction refuses rather than judge liveness from a stale index.
    engine.roll_journal().unwrap();
    let err = engine.compact(0).unwrap_err();
    assert!(
        matches!(err, Error::IndexStale { .. }),
        "compaction must refuse a stale index, got: {err:?}"
    );
    let err = engine.compact_with_retention(0, None).unwrap_err();
    assert!(matches!(err, Error::IndexStale { .. }));

    // Once the index can take it again, compaction first replays the missing
    // commit from the journal, then proceeds and keeps it.
    repair_index_version_inserts(tmp.path());
    let stats = engine.compact(0).unwrap();
    assert!(stats.segments_compacted >= 1);
    assert_eq!(
        read(&engine, "durable.txt"),
        Some(b"journaled but not indexed".to_vec())
    );

    // Delete test: nothing but the index is lost, so the commit survives a
    // rebuild from the compacted journal alone.
    drop(engine);
    wipe_index(tmp.path());
    let engine = open(tmp.path());
    assert_eq!(
        read(&engine, "durable.txt"),
        Some(b"journaled but not indexed".to_vec())
    );
    assert_eq!(
        read(&engine, "before.txt"),
        Some(b"indexed normally".to_vec())
    );
}

#[test]
fn a_failed_index_apply_is_caught_up_by_the_next_write() {
    let (tmp, mut engine) = fresh();
    engine.put("before.txt", &b"indexed normally"[..]).unwrap();
    break_index_version_inserts(tmp.path());
    let err = engine
        .put("durable.txt", &b"journaled but not indexed"[..])
        .unwrap_err();
    assert!(matches!(err, Error::IndexBehind { .. }), "{err:?}");
    assert_eq!(read(&engine, "durable.txt"), None);

    // Writes that do not touch object versions would still apply. They must
    // neither skip the missing record nor land behind a stale index.
    let next = engine.next_lsn();
    let err = engine.set_config("probe", "1").unwrap_err();
    assert!(matches!(err, Error::IndexStale { .. }), "{err:?}");
    assert_eq!(engine.next_lsn(), next, "nothing may be appended");

    // The next write after the index recovers replays the missing commit,
    // without a restart, and lands after it.
    repair_index_version_inserts(tmp.path());
    engine.put("after.txt", &b"next write"[..]).unwrap();
    assert_eq!(
        read(&engine, "durable.txt"),
        Some(b"journaled but not indexed".to_vec())
    );
    assert_eq!(read(&engine, "after.txt"), Some(b"next write".to_vec()));
    engine.require_current_index().unwrap();

    drop(engine);
    wipe_index(tmp.path());
    let engine = open(tmp.path());
    assert_eq!(
        read(&engine, "durable.txt"),
        Some(b"journaled but not indexed".to_vec())
    );
}

#[test]
fn an_index_older_than_the_retained_journal_is_rebuilt_at_open() {
    let (tmp, mut engine) = fresh();
    engine.put("kept.txt", &b"kept"[..]).unwrap();
    engine.put("gone.txt", &b"deleted"[..]).unwrap();
    // Snapshot the index as a power loss could leave it after compaction:
    // durable up to here, missing everything later.
    engine.checkpoint().unwrap();
    drop(engine);
    let saved = tmp.path().join("index.saved");
    std::fs::copy(tmp.path().join("index.db"), &saved).unwrap();

    let mut engine = open(tmp.path());
    // Purged history is not copied forward, so only the dropped segment
    // ever recorded that this object is gone.
    engine.delete("gone.txt").unwrap();
    engine.purge_with_lsn("gone.txt").unwrap().unwrap();
    engine.roll_journal().unwrap();
    engine.put("later.txt", &b"later"[..]).unwrap();
    let stats = engine.compact(0).unwrap();
    assert!(stats.segments_compacted >= 1);
    drop(engine);

    // Put the old index back. Its cursor is now older than the first record
    // the journal holds, so replay cannot catch it up.
    wipe_index(tmp.path());
    std::fs::copy(&saved, tmp.path().join("index.db")).unwrap();
    let (engine, recovery) = lg_core::engine::Engine::open(
        tmp.path(),
        lg_core::durability::PlatformDurability,
        config(),
    )
    .unwrap();
    assert!(recovery.index_rebuilt);
    assert_eq!(read(&engine, "kept.txt"), Some(b"kept".to_vec()));
    assert_eq!(read(&engine, "later.txt"), Some(b"later".to_vec()));
    assert_eq!(
        read(&engine, "gone.txt"),
        None,
        "a delete dropped by compaction must not come back"
    );
}

#[test]
fn checkpoints_record_a_durable_index_and_skip_an_idle_journal() {
    let (_tmp, mut engine) = fresh();
    assert_eq!(engine.checkpoint().unwrap(), None);
    engine.put("a.txt", &b"a"[..]).unwrap();
    let first = engine.checkpoint().unwrap().unwrap();
    assert_eq!(engine.index().checkpoint_lsn().unwrap(), Some(first));
    let next = engine.next_lsn();
    assert_eq!(engine.checkpoint().unwrap(), Some(first));
    assert_eq!(
        engine.next_lsn(),
        next,
        "an idle checkpoint appends nothing"
    );
    engine.put("b.txt", &b"b"[..]).unwrap();
    let second = engine.checkpoint().unwrap().unwrap();
    assert!(second > first);
}

// ---- compaction must not depend on the journal order it rewrites ----
//
// Copy-forward re-appends old records at the tail, after records in segments
// that were not compacted. Each test below puts an object's history across a
// compacted and an uncompacted segment, then checks the live index, a rebuilt
// index, and the next write.

#[test]
fn compaction_keeps_the_newest_version_as_the_head() {
    let (tmp, mut engine) = fresh();
    engine.put("doc", &b"version one"[..]).unwrap();
    engine.roll_journal().unwrap();
    engine.put("doc", &b"version two"[..]).unwrap();

    // Only the segment holding version 1 is closed, so only it is copied.
    let stats = engine.compact(0).unwrap();
    assert_eq!(stats.segments_compacted, 1);
    assert_eq!(read(&engine, "doc"), Some(b"version two".to_vec()));

    let next = engine.put("doc", &b"version three"[..]).unwrap();
    assert_eq!(next.version, 3, "the next write must not reuse version 2");
    assert_eq!(read(&engine, "doc"), Some(b"version three".to_vec()));

    drop(engine);
    wipe_index(tmp.path());
    let engine = open(tmp.path());
    assert_eq!(read(&engine, "doc"), Some(b"version three".to_vec()));
    assert_eq!(engine.head("doc").unwrap().unwrap().version, 3);
}

#[test]
fn compaction_does_not_resurrect_a_deleted_object_after_rebuild() {
    let (tmp, mut engine) = fresh();
    let data = big(7);
    engine.put("gone", &data[..]).unwrap();
    engine.roll_journal().unwrap();
    // The delete stays behind in the active segment; the commit it deletes
    // is copied forward past it.
    engine.delete("gone").unwrap();

    engine.compact(0).unwrap();
    assert_eq!(read(&engine, "gone"), None);

    drop(engine);
    wipe_index(tmp.path());
    let mut engine = open(tmp.path());
    assert_eq!(read(&engine, "gone"), None, "resurrected by index rebuild");

    // Still recoverable from Trash, with the original deletion time.
    let trash = engine.reader().list_trash("", None, 10).unwrap();
    assert_eq!(trash.len(), 1);
    assert_eq!(trash[0].name, "gone");
    engine.restore_with_lsn("gone").unwrap().unwrap();
    assert_eq!(read(&engine, "gone"), Some(data));
}

#[test]
fn compaction_does_not_let_an_old_delete_remove_newer_versions() {
    let (tmp, mut engine) = fresh();
    engine.put("doc", &b"before the delete"[..]).unwrap();
    // `delete` tombstones every live version of the object at that moment.
    engine.delete("doc").unwrap();
    engine.roll_journal().unwrap();
    let after = engine.put("doc", &b"after the delete"[..]).unwrap();
    assert_eq!(after.version, 2);

    engine.compact(0).unwrap();
    assert_eq!(
        read(&engine, "doc"),
        Some(b"after the delete".to_vec()),
        "a copied delete removed a version committed after it"
    );

    drop(engine);
    wipe_index(tmp.path());
    let engine = open(tmp.path());
    assert_eq!(read(&engine, "doc"), Some(b"after the delete".to_vec()));
    // The deleted version stays in Trash; the newer one stays live.
    let versions = engine.versions("doc").unwrap();
    assert_eq!(versions.len(), 2);
    assert!(versions
        .iter()
        .any(|v| v.version == 1 && v.deleted_at_unix_ms.is_some()));
    assert!(versions
        .iter()
        .any(|v| v.version == 2 && v.deleted_at_unix_ms.is_none()));
}

#[test]
fn compaction_does_not_reuse_a_version_number_held_by_trash() {
    let (tmp, mut engine) = fresh();
    engine.put("doc", &b"version one"[..]).unwrap();
    engine.roll_journal().unwrap();
    engine.put("doc", &b"version two"[..]).unwrap();
    engine.delete("doc").unwrap();

    // Version 1 is copied forward, so it now has the highest journal position
    // even though version 2 is newer.
    engine.compact(0).unwrap();

    let next = engine.put("doc", &b"version three"[..]).unwrap();
    assert_eq!(next.version, 3, "version 2 is still in Trash");
    assert_eq!(
        read(&engine, "doc"),
        Some(b"version three".to_vec()),
        "an acknowledged write must be readable"
    );

    drop(engine);
    wipe_index(tmp.path());
    let engine = open(tmp.path());
    assert_eq!(read(&engine, "doc"), Some(b"version three".to_vec()));
}

#[test]
fn repeated_compaction_keeps_live_index_and_rebuild_identical() {
    let (tmp, mut engine) = fresh();
    engine.put("a", &b"a1"[..]).unwrap();
    engine.put("b", &b"b1"[..]).unwrap();
    engine.put("c", &big(3)[..]).unwrap();
    engine.roll_journal().unwrap();
    engine.put("a", &b"a2"[..]).unwrap();
    engine.delete("b").unwrap();
    engine.delete("c").unwrap();
    engine.compact(0).unwrap();

    engine.roll_journal().unwrap();
    engine.put("b", &b"b2"[..]).unwrap();
    engine.restore_with_lsn("c").unwrap().unwrap();
    engine.compact(0).unwrap();
    engine.roll_journal().unwrap();
    engine.compact(0).unwrap();

    let snapshot = |engine: &TestEngine| {
        let mut names = Vec::new();
        for name in ["a", "b", "c"] {
            let mut versions = engine
                .versions(name)
                .unwrap()
                .into_iter()
                .map(|v| (v.version, v.deleted_at_unix_ms, v.content_hash))
                .collect::<Vec<_>>();
            versions.sort();
            let head = engine.head(name).unwrap().map(|v| v.version);
            names.push((name, head, versions, read(engine, name)));
        }
        names
    };
    let live = snapshot(&engine);
    assert_eq!(live[0].3, Some(b"a2".to_vec()));
    assert_eq!(live[1].3, Some(b"b2".to_vec()));
    assert_eq!(live[2].3, Some(big(3)));

    drop(engine);
    wipe_index(tmp.path());
    let engine = open(tmp.path());
    assert_eq!(snapshot(&engine), live);
}

#[test]
fn a_replicated_record_below_the_cursor_must_match_local_history() {
    let (_tmp_primary, mut primary) = fresh();
    let (_tmp_follower, mut follower) = fresh();
    primary.put("shared.txt", &b"same history"[..]).unwrap();
    let records = primary.read_records_from(0, 10).unwrap();
    for (lsn, record) in &records {
        follower.apply_replicated_record(*lsn, record).unwrap();
    }

    // A genuine retry of a record already held is still idempotent.
    let (lsn, record) = &records[0];
    follower.apply_replicated_record(*lsn, record).unwrap();
    assert_eq!(follower.next_lsn(), 1);

    // A different record at the same position is not.
    let (_tmp_other, mut other) = fresh();
    other.put("shared.txt", &b"other history"[..]).unwrap();
    let foreign = other.record_at(0).unwrap().unwrap();
    let err = follower.apply_replicated_record(0, &foreign).unwrap_err();
    assert!(
        matches!(err, Error::ReplicationDiverged { lsn: 0, .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(follower.next_lsn(), 1);
    assert_eq!(
        read(&follower, "shared.txt"),
        Some(b"same history".to_vec())
    );
}

#[test]
fn reading_records_from_the_middle_skips_earlier_segments_exactly() {
    let (_tmp, mut engine) = fresh();
    for i in 0..12u8 {
        engine.put(&format!("doc-{i}"), &[i; 16][..]).unwrap();
        if i % 3 == 2 {
            engine.roll_journal().unwrap();
        }
    }
    let all = engine.read_records_from(0, 100).unwrap();
    assert_eq!(all.len(), 12);
    for from in 0..13u64 {
        let tail = engine.read_records_from(from, 100).unwrap();
        assert_eq!(tail, all[from as usize..].to_vec(), "from lsn {from}");
        let one = engine.read_records_from(from, 1).unwrap();
        assert_eq!(
            one,
            all[from as usize..]
                .iter()
                .take(1)
                .cloned()
                .collect::<Vec<_>>()
        );
        assert_eq!(
            engine.record_at(from).unwrap(),
            all.get(from as usize).map(|(_, record)| record.clone())
        );
    }

    // After compaction removes old segments, earlier LSNs are simply absent.
    engine.compact(0).unwrap();
    assert_eq!(engine.record_at(0).unwrap(), None);
    let floor = engine.journal_history_floor().unwrap();
    assert!(floor > 0);
    assert_eq!(engine.read_records_from(0, 1).unwrap()[0].0, floor);
}

#[test]
fn replication_read_records_and_replay_to_follower() {
    let (_tmp_primary, mut primary) = fresh();
    let (_tmp_follower, mut follower) = fresh();

    // 1. Put objects on primary
    primary.put("doc1.txt", &b"first doc"[..]).unwrap();
    let big_data = vec![65u8; 100_000];
    primary.put("big.bin", &big_data[..]).unwrap();
    primary.delete("doc1.txt").unwrap();

    // 2. Read records from primary starting from LSN 0
    let records = primary.read_records_from(0, 100).unwrap();
    assert_eq!(records.len(), 3); // doc1.txt commit, big.bin commit, doc1.txt tombstone

    // 3. For any chunked object, ensure follower copies chunks before committing
    for (lsn, record) in records {
        if let lg_core::journal::Record::ObjectCommit(commit) = &record {
            if let lg_core::journal::Body::Chunked(chunks) = &commit.body {
                for chunk_ref in chunks {
                    let mut buf = Vec::new();
                    primary
                        .read_blob(&chunk_ref.hash, &mut buf)
                        .unwrap()
                        .unwrap();
                    follower.repair_blob(&chunk_ref.hash, &buf).unwrap();
                }
            }
        }
        follower.apply_replicated_record(lsn, &record).unwrap();
    }

    // 4. Follower state mirrors primary exactly
    assert_eq!(read(&follower, "doc1.txt"), None);
    assert_eq!(read(&follower, "big.bin"), Some(big_data));
    assert_eq!(follower.next_lsn(), primary.next_lsn());
}

#[test]
fn blob_read_and_peer_repair() {
    let (_tmp, mut engine) = fresh();

    let data = b"immutable chunk data";
    let hash = lg_core::hash::Blake3::of(data);

    // Write chunk
    engine.repair_blob(&hash, data).unwrap();

    // Read chunk
    let mut buf = Vec::new();
    let count = engine.read_blob(&hash, &mut buf).unwrap().unwrap();
    assert_eq!(count, data.len() as u64);
    assert_eq!(buf, data);
}

#[test]
fn compaction_respects_replication_retention_floor() {
    let (_tmp, mut engine) = fresh();

    // Segment 1 (LSN 1)
    engine.put("doc1.txt", &b"doc one"[..]).unwrap();
    engine.roll_journal().unwrap();

    // Segment 2 (LSN 2)
    engine.put("doc2.txt", &b"doc two"[..]).unwrap();
    engine.roll_journal().unwrap();

    // Active Segment (LSN 3)
    engine.put("doc3.txt", &b"doc three"[..]).unwrap();

    // Compact with retention floor = 1 (follower is at LSN 1)
    let stats = engine.compact_with_retention(0, Some(1)).unwrap();
    // Segment 1 and 2 are preserved because their LSNs are >= retention floor 1
    assert_eq!(stats.segments_compacted, 0);

    // Compact with retention floor = 3 (follower has caught up to LSN 3)
    let stats2 = engine.compact_with_retention(0, Some(3)).unwrap();
    // Now older segments can be safely compacted
    assert!(stats2.segments_compacted >= 1);
}

#[test]
fn read_blob_verifies_before_streaming_on_corrupted_chunk() {
    let (_tmp, mut engine) = fresh();

    let original_data = b"pristine cryptographic content";
    let hash = lg_core::hash::Blake3::of(original_data);
    engine.repair_blob(&hash, original_data).unwrap();

    // Corrupt the blob on disk
    let hex = hash.to_hex();
    let blob_path = engine
        .layout()
        .blobs()
        .join(&hex[0..2])
        .join(&hex[2..4])
        .join(&hex);
    std::fs::write(&blob_path, b"corrupted bytes on storage").unwrap();

    // Calling read_blob must fail and write 0 bytes to the output buffer
    let mut out = Vec::new();
    let res = engine.read_blob(&hash, &mut out);
    assert!(res.is_err());
    assert!(
        out.is_empty(),
        "never stream unverified bytes on corrupt chunk"
    );
}

#[test]
fn compaction_does_not_leak_chunk_refcounts() {
    let (_tmp, mut engine) = fresh();

    // Large multi-chunk object (> inline threshold)
    let payload = vec![42u8; 100_000];
    let committed = engine.put("large_file.bin", &payload[..]).unwrap();
    engine.roll_journal().unwrap();

    // Verify chunk refcounts before compaction
    let body = engine
        .index()
        .body(&committed.object_id, committed.version)
        .unwrap()
        .unwrap();
    let lg_core::journal::Body::Chunked(chunks) = body else {
        panic!("expected chunked body");
    };
    for chunk in &chunks {
        let state = engine.index().chunk_state(&chunk.hash).unwrap().unwrap();
        assert_eq!(state.refcount, 1, "initial refcount should be 1");
    }

    // Run compaction (copies live record forward)
    let stats = engine.compact(0).unwrap();
    assert!(stats.records_copied >= 1);

    // Verify chunk refcounts after compaction are STILL 1 (NOT 2)
    for chunk in &chunks {
        let state = engine.index().chunk_state(&chunk.hash).unwrap().unwrap();
        assert_eq!(
            state.refcount, 1,
            "refcount should remain 1 after compaction"
        );
    }

    // Delete the object
    engine.delete("large_file.bin").unwrap();

    // Verify chunk refcount dropped to 0 and tombstone is set
    for chunk in &chunks {
        let state = engine.index().chunk_state(&chunk.hash).unwrap().unwrap();
        assert_eq!(state.refcount, 0, "refcount should drop to 0 on deletion");
        assert!(
            state.tombstoned_at_unix_ms.is_some(),
            "chunk should be tombstoned"
        );
    }
}

// ---- journal history missing beneath a populated index ----

/// The index only applies records after their journal sync. If the journal on
/// disk ends before the index cursor, acknowledged history has vanished: the
/// engine must refuse to open rather than hand those LSNs to new records.
/// A plain rebuild refuses too, because it would throw away the only evidence;
/// a salvage is the explicit way to accept the shorter journal.
#[test]
fn an_index_ahead_of_the_journal_refuses_to_open_until_salvaged() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    let first_len;
    let segment;
    {
        let mut engine = open(tmp.path());
        engine.put("kept", &b"first"[..]).unwrap();
        segment = journal::list_segments(&tmp.path().join("journal"))
            .unwrap()
            .pop()
            .unwrap()
            .path;
        first_len = std::fs::metadata(&segment).unwrap().len();
        engine.put("lost", &b"second"[..]).unwrap();
    }

    // Simulate storage that lost a synced record: cut the journal back to the
    // first commit while the index still remembers the second.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&segment)
        .unwrap()
        .set_len(first_len)
        .unwrap();

    match Engine::<PlatformDurability, lg_core::chunk::FixedChunker>::open(
        tmp.path(),
        PlatformDurability,
        config(),
    ) {
        Err(Error::IndexAhead {
            index_next,
            journal_next,
        }) => {
            assert_eq!(index_next, 2);
            assert_eq!(journal_next, 1);
        }
        Err(other) => panic!("expected IndexAhead, got {other}"),
        Ok(_) => panic!("an index ahead of the journal must not open"),
    }

    let refused = Engine::<PlatformDurability, lg_core::chunk::FixedChunker>::rebuild_index(
        tmp.path(),
        PlatformDurability,
        config(),
    );
    assert!(matches!(refused, Err(Error::IndexAhead { .. })));
    assert!(tmp.path().join("index.db").exists(), "the evidence is kept");

    let (engine, _) = Engine::<PlatformDurability, lg_core::chunk::FixedChunker>::rebuild_index(
        tmp.path(),
        PlatformDurability,
        salvage_config(),
    )
    .unwrap();
    assert_eq!(read(&engine, "kept").as_deref(), Some(&b"first"[..]));
    assert_eq!(read(&engine, "lost"), None);
    assert_eq!(engine.next_lsn(), 1);
}

fn salvage_config() -> EngineConfig {
    let mut config = config();
    config.journal.replay_policy = journal::ReplayPolicy::SalvagePrefix;
    config
}

/// One flipped bit in the newest segment used to cut every acknowledged write
/// after it out of the journal before the engine noticed the index had already
/// applied them. Neither opening nor rebuilding may touch the journal now.
#[test]
fn rot_in_the_tail_segment_never_costs_acknowledged_history_silently() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    {
        let mut engine = open(tmp.path());
        for i in 0..50 {
            engine
                .put(&format!("doc{i}"), format!("body {i}").as_bytes())
                .unwrap();
        }
    }
    let segment = journal::list_segments(&tmp.path().join("journal"))
        .unwrap()
        .pop()
        .unwrap()
        .path;
    let good = std::fs::read(&segment).unwrap();
    let mut rotten = good.clone();
    let in_first_record = journal::SEGMENT_HEADER_LEN + journal::frame::FRAME_HEADER_LEN + 3;
    rotten[in_first_record] ^= 0x04;
    std::fs::write(&segment, &rotten).unwrap();

    for rebuild in [false, true] {
        let result = if rebuild {
            Engine::rebuild_index(tmp.path(), PlatformDurability, config()).map(|_| ())
        } else {
            Engine::open(tmp.path(), PlatformDurability, config()).map(|_| ())
        };
        assert!(
            matches!(
                result,
                Err(Error::Journal(
                    lg_core::error::JournalIntegrity::DamagedTail { lsn: 0, .. }
                ))
            ),
            "rebuild: {rebuild}, got {result:?}"
        );
        assert_eq!(std::fs::read(&segment).unwrap(), rotten);
    }

    // With the journal restored, every object is there: nothing was lost.
    std::fs::write(&segment, &good).unwrap();
    {
        let engine = open(tmp.path());
        assert_eq!(engine.list("", None, 1_000).unwrap().len(), 50);
    }

    // Accepting the loss keeps the cut history beside the journal.
    std::fs::write(&segment, &rotten).unwrap();
    let (engine, recovery) =
        Engine::rebuild_index(tmp.path(), PlatformDurability, salvage_config()).unwrap();
    assert!(engine.list("", None, 1_000).unwrap().is_empty());
    let kept = journal::list_orphans(&tmp.path().join("journal")).unwrap();
    assert_eq!(kept, recovery.journal.set_aside);
    assert_eq!(
        std::fs::read(&kept[0]).unwrap(),
        &rotten[journal::SEGMENT_HEADER_LEN..]
    );
}

/// A salvage leaves the payloads of the history it set aside unreferenced.
/// Collecting them would finish off exactly what the set-aside files are kept
/// to recover, so garbage collection waits until the operator moves them.
#[test]
fn garbage_collection_waits_while_journal_history_is_set_aside() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    {
        let mut engine = open(tmp.path());
        engine.put("first", &big(1)[..]).unwrap();
        engine.roll_journal().unwrap();
        engine.put("second", &big(2)[..]).unwrap();
    }
    let journal_dir = tmp.path().join("journal");
    let segments = journal::list_segments(&journal_dir).unwrap();
    let mut bytes = std::fs::read(&segments[0].path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    std::fs::write(&segments[0].path, &bytes).unwrap();

    let (mut engine, _) =
        Engine::rebuild_index(tmp.path(), PlatformDurability, salvage_config()).unwrap();
    assert!(engine.head("second").unwrap().is_none());
    let blobs = engine.scrub().unwrap().blobs_checked;
    assert!(blobs > 0);
    for apply in [false, true] {
        let result = if apply {
            engine.collect_garbage(u64::MAX)
        } else {
            engine.preview_garbage(u64::MAX)
        };
        assert!(
            matches!(result, Err(Error::JournalSetAside { ref files, .. }) if !files.is_empty())
        );
    }
    assert_eq!(engine.scrub().unwrap().blobs_checked, blobs);

    for file in engine.journal_set_aside().unwrap() {
        std::fs::rename(&file, tmp.path().join(file.file_name().unwrap())).unwrap();
    }
    assert!(engine.collect_garbage(u64::MAX).unwrap().blobs_removed > 0);
}

/// A rebuild that is going to refuse must do so before it removes the index.
#[test]
fn a_refused_rebuild_keeps_the_index() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    {
        let mut engine = open(tmp.path());
        engine.put("a", &b"one"[..]).unwrap();
        engine.roll_journal().unwrap();
        engine.put("b", &b"two"[..]).unwrap();
    }
    let first = journal::list_segments(&tmp.path().join("journal")).unwrap()[0]
        .path
        .clone();
    let mut bytes = std::fs::read(&first).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    std::fs::write(&first, &bytes).unwrap();

    let result = Engine::rebuild_index(tmp.path(), PlatformDurability, config()).map(|_| ());
    assert!(matches!(
        result,
        Err(Error::Journal(
            lg_core::error::JournalIntegrity::DamagedHistory { .. }
        ))
    ));
    assert!(tmp.path().join("index.db").exists());
}

/// Rebuilding must take the data directory lock before it removes anything:
/// on platforms that allow unlinking open files, a rebuild aimed at a running
/// node would otherwise delete its index underneath it.
#[test]
fn rebuild_index_never_touches_a_locked_directory() {
    let (tmp, mut engine) = fresh();
    engine.put("present", &b"still here"[..]).unwrap();
    let index = tmp.path().join("index.db");
    let before = std::fs::metadata(&index).unwrap().len();

    let rebuilt = Engine::<PlatformDurability, lg_core::chunk::FixedChunker>::rebuild_index(
        tmp.path(),
        PlatformDurability,
        config(),
    );
    assert!(matches!(rebuilt, Err(Error::DataDirLocked { .. })));
    assert!(index.exists(), "the running node's index was not removed");
    assert!(std::fs::metadata(&index).unwrap().len() >= before);
    assert_eq!(
        read(&engine, "present").as_deref(),
        Some(&b"still here"[..])
    );
    engine.put("after", &b"writes continue"[..]).unwrap();
}

/// Inline bodies are served from the derived index. A same-length change to
/// the cached bytes passes SQLite's structural checks, so the read path must
/// prove the bytes against the manifest hash itself, including range reads.
/// Rebuilding the index restores the journal's copy.
#[test]
fn a_damaged_inline_body_fails_the_read_and_a_rebuild_restores_it() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    {
        let mut engine = open(tmp.path());
        engine.put("pet", &b"cat"[..]).unwrap();
    }
    {
        let conn = rusqlite::Connection::open(tmp.path().join("index.db")).unwrap();
        let changed = conn
            .execute(
                "UPDATE object_versions SET inline_body = ?1 WHERE name = 'pet'",
                [b"bat".to_vec()],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }

    let engine = open(tmp.path());
    let mut out = Vec::new();
    assert!(matches!(
        engine.get("pet", &mut out),
        Err(Error::ChecksumMismatch { .. })
    ));
    assert!(out.is_empty(), "no unverified byte reached the caller");
    let mut ranged = Vec::new();
    assert!(matches!(
        engine.get_range("pet", 1, 1, &mut ranged),
        Err(Error::ChecksumMismatch { .. })
    ));
    assert!(ranged.is_empty());
    drop(engine);

    let (engine, _) = Engine::<PlatformDurability, lg_core::chunk::FixedChunker>::rebuild_index(
        tmp.path(),
        PlatformDurability,
        config(),
    )
    .unwrap();
    assert_eq!(read(&engine, "pet").as_deref(), Some(&b"cat"[..]));
}

/// Count frames of one kind across every live journal segment.
fn frames_of_kind(root: &Path, wanted: u8) -> usize {
    let mut count = 0;
    journal::replay(
        &root.join("journal"),
        lg_core::NodeId::ZERO,
        0,
        |_, kind, _, _| {
            if kind == wanted {
                count += 1;
            }
            Ok(())
        },
    )
    .unwrap();
    count
}

/// An optional record kind written by a newer version changes no state this
/// version knows about, but the index cursor must still move past it, or the
/// writer reports a stale index forever. Compaction carries it verbatim.
#[test]
fn an_unknown_optional_record_neither_stalls_the_writer_nor_vanishes_in_compaction() {
    const FUTURE_KIND: u8 = 200;
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    {
        let mut engine = open(tmp.path());
        engine.put("before", &b"one"[..]).unwrap();
    }
    let segment = journal::list_segments(&tmp.path().join("journal"))
        .unwrap()
        .pop()
        .unwrap()
        .path;
    {
        use std::io::Write;
        let mut frame = Vec::new();
        journal::frame::encode_into(&mut frame, FUTURE_KIND, 0, b"from the future").unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&segment)
            .unwrap();
        file.write_all(&frame).unwrap();
        file.sync_all().unwrap();
    }

    let mut engine = open(tmp.path());
    assert_eq!(engine.next_lsn(), 2);
    engine.require_current_index().unwrap();
    engine.put("after", &b"two"[..]).unwrap();
    assert_eq!(read(&engine, "before").as_deref(), Some(&b"one"[..]));
    assert_eq!(read(&engine, "after").as_deref(), Some(&b"two"[..]));

    engine.roll_journal().unwrap();
    let stats = engine.compact(0).unwrap();
    assert!(
        stats.segments_compacted >= 1,
        "the segment holding it was compacted"
    );
    engine.require_current_index().unwrap();
    drop(engine);
    assert_eq!(frames_of_kind(tmp.path(), FUTURE_KIND), 1);

    let mut engine = open(tmp.path());
    engine.require_current_index().unwrap();
    engine.put("later", &b"three"[..]).unwrap();
    drop(engine);
    wipe_index(tmp.path());
    let engine = open(tmp.path());
    engine.require_current_index().unwrap();
    assert_eq!(read(&engine, "after").as_deref(), Some(&b"two"[..]));
    assert_eq!(read(&engine, "later").as_deref(), Some(&b"three"[..]));
}

/// Prefix ranges must include names whose next character is U+10FFFF. The
/// upper bound is the prefix followed by a byte no UTF-8 string can contain,
/// so every extension of the prefix sorts below it under binary collation.
#[test]
fn prefix_listing_includes_the_highest_code_point() {
    let (_tmp, mut engine) = fresh();
    let names = [
        "a",
        "a\u{10FFFF}",
        "a\u{10FFFF}tail",
        "ab",
        "b",
        "\u{10FFFF}top",
    ];
    for name in names {
        engine.put(name, &b"x"[..]).unwrap();
    }

    let listed = |prefix: &str| engine.list(prefix, None, 100).unwrap();
    assert_eq!(
        listed("a"),
        vec!["a", "ab", "a\u{10FFFF}", "a\u{10FFFF}tail"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        listed("a\u{10FFFF}"),
        vec!["a\u{10FFFF}".to_string(), "a\u{10FFFF}tail".to_string()]
    );
    assert_eq!(
        listed("").len(),
        names.len(),
        "an empty prefix lists everything"
    );
    assert_eq!(listed("\u{10FFFF}"), vec!["\u{10FFFF}top".to_string()]);
}

// ---- staging outside the engine ----

fn loose_path(root: &Path, data: &[u8]) -> std::path::PathBuf {
    let hex = Blake3::of(data).to_hex();
    root.join("blobs")
        .join(&hex[0..2])
        .join(&hex[2..4])
        .join(&hex)
}

/// Two uploads can stage at once; identity is assigned at commit, under the
/// engine, so the second commit to a name becomes the next version.
#[test]
fn two_uploads_stage_concurrently_and_commit_in_order() {
    let (_tmp, mut engine) = fresh();
    let first = engine.begin_put("shared").unwrap();
    let second = engine.begin_put("shared").unwrap();

    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| first.write(&big(1)[..]).unwrap());
        let b = scope.spawn(|| second.write(&big(2)[..]).unwrap());
        (a.join().unwrap(), b.join().unwrap())
    });

    let committed_b = engine.commit_put(b, Vec::new(), None, None, None).unwrap();
    let committed_a = engine.commit_put(a, Vec::new(), None, None, None).unwrap();
    assert_eq!(committed_b.version + 1, committed_a.version);
    assert_eq!(read(&engine, "shared").as_deref(), Some(&big(1)[..]));
    assert!(
        engine.sessions().unwrap().is_empty(),
        "both sessions were discarded"
    );
}

/// A chunk an upload deduplicated against while staging is pinned: a
/// collection running before the upload commits must leave it in place.
#[test]
fn a_chunk_pinned_by_a_staging_upload_survives_collection() {
    let (tmp, mut engine) = fresh();
    engine.put("old", &big(3)[..]).unwrap();
    engine.delete("old").unwrap();
    engine.purge_with_lsn("old").unwrap();

    let stager = engine.begin_put("new").unwrap();
    let staged = stager.write(&big(3)[..]).unwrap();
    assert!(loose_path(tmp.path(), &big(3)).exists());

    let stats = engine.collect_garbage(u64::MAX / 2).unwrap();
    assert!(stats.chunks_pinned >= 1, "{stats:?}");
    assert!(
        loose_path(tmp.path(), &big(3)).exists(),
        "a pinned chunk is never unlinked"
    );

    engine
        .commit_put(staged, Vec::new(), None, None, None)
        .unwrap();
    assert_eq!(read(&engine, "new").as_deref(), Some(&big(3)[..]));

    // Once committed, the reference protects it; once purged, it is fair game.
    engine.delete("new").unwrap();
    engine.purge_with_lsn("new").unwrap();
    let stats = engine.collect_garbage(u64::MAX / 2).unwrap();
    assert_eq!(stats.chunks_pinned, 0);
    assert!(!loose_path(tmp.path(), &big(3)).exists());
}

/// If a staged chunk is gone by commit time, the commit is refused before
/// anything is appended to the journal, and the session is discarded.
#[test]
fn a_staged_chunk_that_vanished_refuses_the_commit() {
    let (tmp, mut engine) = fresh();
    let stager = engine.begin_put("doomed").unwrap();
    let staged = stager.write(&big(4)[..]).unwrap();
    let lsn_before = engine.next_lsn();

    std::fs::remove_file(loose_path(tmp.path(), &big(4))).unwrap();
    let result = engine.commit_put(staged, Vec::new(), None, None, None);
    assert!(matches!(result, Err(Error::StagedChunkVanished { .. })));
    assert_eq!(engine.next_lsn(), lsn_before, "nothing reached the journal");
    assert_eq!(read(&engine, "doomed"), None);
    assert!(engine.sessions().unwrap().is_empty());
}

/// A staged upload committed with a retry token that already committed for
/// the same name returns the earlier commit instead of writing twice.
#[test]
fn a_staged_retry_with_a_committed_token_does_not_write_twice() {
    let (_tmp, mut engine) = fresh();
    let first = engine
        .put_idempotent("doc", "token-1", &big(5)[..])
        .unwrap();
    let stager = engine.begin_put("doc").unwrap();
    let staged = stager.write(&big(6)[..]).unwrap();
    let again = engine
        .commit_put(staged, Vec::new(), Some("token-1"), None, None)
        .unwrap();
    assert_eq!(again.version, first.version);
    assert_eq!(read(&engine, "doc").as_deref(), Some(&big(5)[..]));
}

/// A resumable chunk is staged under its session's encryption decision, not
/// whatever key the engine holds now, so one session never mixes schemes.
#[test]
fn a_resumable_chunk_follows_its_sessions_scheme() {
    let (_tmp, mut engine) = fresh();
    let session = engine.create_upload_session("plain-session").unwrap();
    let key = lg_core::crypto::MasterKey::from_passphrase("later key", None).unwrap();
    engine.set_crypto(Some(lg_core::crypto::CryptoSuite::new(key)));

    let data = vec![7u8; 1000];
    let (_, len) = engine.stage_upload_chunk(&session, 0, &data[..]).unwrap();
    assert_eq!(
        len as usize,
        data.len(),
        "stored without encryption overhead"
    );
    assert_eq!(
        engine.upload_session_size(&session).unwrap(),
        data.len() as u64
    );
}

/// Pagination seeks on the cursor. A cursor before the prefix starts at the
/// prefix, one inside it continues strictly after it, and one past the range
/// returns nothing.
#[test]
fn list_cursors_inside_before_and_after_the_prefix() {
    let (_tmp, mut engine) = fresh();
    for name in ["a1", "a2", "a3", "b1", "c1"] {
        engine.put(name, &b"x"[..]).unwrap();
    }
    let page = |after: Option<&str>| engine.list("a", after, 10).unwrap();
    assert_eq!(page(None), vec!["a1", "a2", "a3"]);
    assert_eq!(page(Some("0")), vec!["a1", "a2", "a3"]);
    assert_eq!(page(Some("a1")), vec!["a2", "a3"]);
    assert_eq!(page(Some("a3")), Vec::<String>::new());
    assert_eq!(page(Some("b")), Vec::<String>::new());
    assert_eq!(engine.list("", Some("a3"), 2).unwrap(), vec!["b1", "c1"]);

    let details = engine.list_details("a", Some("a1"), 10).unwrap();
    assert_eq!(
        details.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(),
        vec!["a2", "a3"]
    );
}

// ---- durable directories ----

/// Durability that records every directory it is asked to flush.
#[derive(Clone, Default)]
struct RecordingDurability {
    synced_dirs: std::sync::Arc<std::sync::Mutex<Vec<std::path::PathBuf>>>,
}

impl lg_core::durability::Durability for RecordingDurability {
    fn sync_file(&self, file: &std::fs::File) -> std::io::Result<()> {
        PlatformDurability.sync_file(file)
    }
    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        self.synced_dirs.lock().unwrap().push(dir.to_path_buf());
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
        "recording"
    }
}

#[test]
fn a_new_blob_flushes_every_fanout_directory_it_created() {
    let durability = RecordingDurability::default();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    lg_core::engine::init_with(&root, &durability).unwrap();
    {
        let synced = durability.synced_dirs.lock().unwrap();
        // The new data directory is flushed into its parent, and the identity
        // files and layout directories into the data directory.
        assert!(synced.contains(&tmp.path().to_path_buf()), "{synced:?}");
        assert!(synced.contains(&root), "{synced:?}");
    }

    let (mut engine, _) = Engine::open(&root, durability.clone(), config()).unwrap();
    durability.synced_dirs.lock().unwrap().clear();
    let body = big(9);
    engine.put("fanout", &body[..]).unwrap();

    let hex = Blake3::of(&body).to_hex();
    let blobs = root.join("blobs");
    let first = blobs.join(&hex[0..2]);
    let second = first.join(&hex[2..4]);
    let synced = durability.synced_dirs.lock().unwrap();
    for dir in [&blobs, &first, &second] {
        assert!(
            synced.contains(dir),
            "{} was not flushed: {synced:?}",
            dir.display()
        );
    }
}

// ---- format compatibility ----

/// An inline `ObjectCommit` payload in the first release's layout (commit
/// 1ff30fe): postcard fields in declaration order, ending at
/// `created_at_unix_ms`, with no `crypto_scheme`. Written byte by byte so the
/// fixture cannot drift with the current struct.
fn layout1_commit(name: &str, body: &[u8]) -> Vec<u8> {
    assert!(name.len() < 128 && body.len() < 128);
    let mut out = Vec::new();
    out.extend_from_slice(&[0x22; 16]); // object_id
    out.push(name.len() as u8);
    out.extend_from_slice(name.as_bytes());
    out.push(1); // version
    out.push(body.len() as u8); // size
    out.extend_from_slice(Blake3::of(body).as_bytes()); // content_hash
    out.push(0); // Body::Inline
    out.push(body.len() as u8);
    out.extend_from_slice(body);
    out.push(0); // user_meta: empty
    out.push(7); // created_at_unix_ms
    out
}

#[test]
fn a_journal_written_by_the_first_release_still_replays() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    // Open once so the active segment and its header exist, then append the
    // old-layout commit as the first record.
    drop(open(tmp.path()));
    let segment = journal::list_segments(&tmp.path().join("journal"))
        .unwrap()
        .pop()
        .unwrap()
        .path;
    let mut frame = Vec::new();
    journal::frame::encode_into(
        &mut frame,
        journal::KIND_OBJECT_COMMIT,
        0,
        &layout1_commit("legacy.txt", b"legacy body"),
    )
    .unwrap();
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&segment)
            .unwrap();
        file.write_all(&frame).unwrap();
    }

    {
        let mut engine = open(tmp.path());
        assert_eq!(
            read(&engine, "legacy.txt").as_deref(),
            Some(&b"legacy body"[..])
        );
        // New history appends after the old record and both survive.
        engine.put("modern.txt", &b"modern"[..]).unwrap();
    }

    wipe_index(tmp.path());
    let engine = open(tmp.path());
    assert_eq!(
        read(&engine, "legacy.txt").as_deref(),
        Some(&b"legacy body"[..])
    );
    assert_eq!(read(&engine, "modern.txt").as_deref(), Some(&b"modern"[..]));
}

// ---- maintenance coordination and retention ----

#[test]
fn destructive_maintenance_waits_for_a_backup_hold() {
    let (_tmp, mut engine) = fresh();
    engine.put("kept", &big(3)[..]).unwrap();
    engine.roll_journal().unwrap();

    let hold = engine.hold_maintenance();
    assert!(engine.maintenance_held());
    for result in [
        engine.pack_small_blobs(u64::MAX).map(|_| ()),
        engine.collect_garbage(u64::MAX).map(|_| ()),
        engine.compact(0).map(|_| ()),
        engine.compact_packs().map(|_| ()),
    ] {
        assert!(
            matches!(result, Err(Error::MaintenanceHeld { .. })),
            "{result:?}"
        );
    }
    // Ordinary writes and reads are unaffected.
    engine.put("during", &b"still writable"[..]).unwrap();
    assert_eq!(read(&engine, "kept").as_deref(), Some(&big(3)[..]));

    drop(hold);
    assert!(!engine.maintenance_held());
    engine.pack_small_blobs(u64::MAX).unwrap();
    engine.compact(0).unwrap();
    assert_eq!(read(&engine, "kept").as_deref(), Some(&big(3)[..]));
}

#[test]
fn a_backup_refuses_a_segment_shorter_than_its_captured_length() {
    let (tmp, mut engine) = fresh();
    engine.put("a", &big(1)[..]).unwrap();
    engine.put("b", &b"small"[..]).unwrap();
    let snapshot = lg_core::backup::capture(&mut engine).unwrap();
    assert!(
        engine.maintenance_held(),
        "the snapshot holds maintenance off"
    );

    // Damage the captured tail out from under the copy.
    let segment = journal::list_segments(&tmp.path().join("journal"))
        .unwrap()
        .pop()
        .unwrap()
        .path;
    let len = std::fs::metadata(&segment).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&segment)
        .unwrap()
        .set_len(len - 3)
        .unwrap();

    let backups = tempfile::tempdir().unwrap();
    let error = lg_core::backup::create_snapshot(snapshot, backups.path(), "short")
        .expect_err("a short copy must not be published");
    assert!(error.to_string().contains("captured length"), "{error}");
    assert!(!backups.path().join("short").exists());
    assert!(
        !engine.maintenance_held(),
        "the hold ends with the snapshot"
    );
}

/// A scrub of a large library takes days. While it reads, writes, packing,
/// collection and compaction all have to go on, and files they move or remove
/// under it must not be reported as damage.
#[test]
fn a_running_scrub_holds_nothing_up_and_raises_no_false_alarm() {
    use lg_core::engine::Pace;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (_tmp, mut engine) = fresh();
    for i in 0..40u8 {
        engine.put(&format!("old{i}"), &big(i)[..]).unwrap();
    }
    engine.pack_small_blobs(u64::MAX).unwrap();
    for i in 40..80u8 {
        engine.put(&format!("old{i}"), &big(i)[..]).unwrap();
    }

    let round = |engine: &mut TestEngine, n: u32| {
        let doomed = format!("old{}", n % 80);
        if engine.delete(&doomed).unwrap() {
            engine.purge_with_lsn(&doomed).unwrap();
        }
        engine
            .put(&format!("new{n}"), &big(n as u8 ^ 0x55)[..])
            .unwrap();
        engine.pack_small_blobs(u64::MAX).unwrap();
        engine.collect_garbage(u64::MAX).unwrap();
        engine.roll_journal().unwrap();
        engine.compact(0).unwrap();
    };
    let started = std::time::Instant::now();
    round(&mut engine, 0);
    // Long enough for several rounds, however slow this disk is.
    let scrub_time = (started.elapsed() * 10).max(Duration::from_millis(500));

    let scrubber = engine.scrubber();
    let engine = std::sync::Mutex::new(engine);
    let surveyed = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let scrub = scope.spawn(|| {
            let bytes = 80.0 * big(0).len() as f64;
            let rate = (bytes / scrub_time.as_secs_f64()) as u64;
            let pace = Pace::new(Some(rate), Default::default());
            scrubber.run(pace, || {
                surveyed.store(true, Ordering::SeqCst);
                engine.lock().unwrap().hold_maintenance()
            })
        });
        let mut rounds = 0u32;
        while !surveyed.load(Ordering::SeqCst) {
            // Nothing holds maintenance off until the survey is over, and
            // that cannot happen while this thread has the engine.
            round(&mut engine.lock().unwrap(), rounds + 1);
            rounds += 1;
        }
        assert!(rounds > 3, "only {rounds} rounds ran beside the scrub");
        let report = scrub.join().unwrap().unwrap();
        assert!(report.is_clean(), "{report:?}");
    });
    let engine = engine.into_inner().unwrap();
    assert!(!engine.maintenance_held(), "the hold ends with the scrub");
    assert!(engine.scrub().unwrap().is_clean());
}

#[test]
fn a_detached_scrub_reports_the_same_damage_as_a_direct_one() {
    let (tmp, mut engine) = fresh();
    for i in 0..6u8 {
        engine.put(&format!("file{i}"), &big(i)[..]).unwrap();
    }
    engine.roll_journal().unwrap();
    engine.put("after", &b"roll"[..]).unwrap();
    let mut blobs = Vec::new();
    rusqlite::Connection::open(tmp.path().join("index.db"))
        .unwrap()
        .prepare("SELECT hash FROM version_chunks ORDER BY hash")
        .unwrap()
        .query_map([], |row| row.get::<_, Vec<u8>>(0))
        .unwrap()
        .for_each(|hash| {
            let hex: String = hash.unwrap().iter().map(|b| format!("{b:02x}")).collect();
            blobs.push(
                tmp.path()
                    .join(format!("blobs/{}/{}/{hex}", &hex[..2], &hex[2..4])),
            );
        });
    std::fs::remove_file(&blobs[0]).unwrap();
    let mut rotten = std::fs::read(&blobs[1]).unwrap();
    rotten[5] ^= 1;
    std::fs::write(&blobs[1], rotten).unwrap();
    let segment = journal::list_segments(&tmp.path().join("journal")).unwrap()[0]
        .path
        .clone();
    let mut bytes = std::fs::read(&segment).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    std::fs::write(&segment, bytes).unwrap();

    let report = engine
        .scrubber()
        .run(lg_core::engine::Pace::unlimited(), || {
            engine.hold_maintenance()
        })
        .unwrap();
    assert_eq!(report, engine.scrub().unwrap());
    assert_eq!(report.missing.len(), 1);
    assert_eq!(report.corrupt.len(), 1);
    assert_eq!(report.journal_damage, [segment]);
}

#[test]
fn a_scrub_keeps_its_pace_and_stops_when_asked() {
    use lg_core::engine::Pace;
    use std::time::{Duration, Instant};

    let (_tmp, mut engine) = fresh();
    for i in 0..10u8 {
        engine.put(&format!("file{i}"), &big(i)[..]).unwrap();
    }
    let bytes = engine.scrub().unwrap().bytes_checked;
    let started = Instant::now();
    engine
        .scrubber()
        .run(Pace::new(Some(bytes * 3), Default::default()), || {
            engine.hold_maintenance()
        })
        .unwrap();
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(300), "too fast: {took:?}");

    // At this rate the pass would take the better part of a day.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pace = Pace::new(Some(1), stop.clone());
    let scrubber = engine.scrubber();
    let started = Instant::now();
    std::thread::scope(|scope| {
        let scrub = scope.spawn(|| scrubber.run(pace, || unreachable!("it never gets that far")));
        std::thread::sleep(Duration::from_millis(50));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(matches!(scrub.join().unwrap(), Err(Error::ScrubStopped)));
    });
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn compaction_keeps_the_newest_bytes_it_is_asked_to() {
    let (_tmp, mut engine) = fresh();
    for i in 0..3u8 {
        engine.put("same-name", &[i; 64][..]).unwrap();
        engine.roll_journal().unwrap();
    }
    let keep_everything = lg_core::engine::RetentionPolicy {
        older_than_ms: 0,
        floor_lsn: None,
        retain_newest_bytes: u64::MAX,
        ..Default::default()
    };
    let stats = engine.compact_with_policy(keep_everything).unwrap();
    assert_eq!(stats.segments_compacted, 0, "{stats:?}");

    let keep_nothing = lg_core::engine::RetentionPolicy {
        retain_newest_bytes: 0,
        ..keep_everything
    };
    let stats = engine.compact_with_policy(keep_nothing).unwrap();
    assert!(stats.segments_compacted > 0, "{stats:?}");
    assert_eq!(read(&engine, "same-name").as_deref(), Some(&[2u8; 64][..]));
}

#[test]
fn compaction_leaves_history_alone_that_it_could_only_copy() {
    let (_tmp, mut engine) = fresh();
    let policy = lg_core::engine::RetentionPolicy {
        min_dead_percent: 25,
        ..Default::default()
    };
    for segment in 0..4u8 {
        for i in 0..20u8 {
            engine.put(&format!("{segment}/{i}"), &[i][..]).unwrap();
        }
        engine.roll_journal().unwrap();
    }
    let stats = engine.compact_with_policy(policy).unwrap();
    assert_eq!(stats.segments_compacted, 0, "all of it is live: {stats:?}");

    // Half of the second segment is dead, enough to rewrite the first two but
    // not all four.
    for i in 0..11u8 {
        engine.delete(&format!("1/{i}")).unwrap();
        engine.purge_with_lsn(&format!("1/{i}")).unwrap();
    }
    let stats = engine
        .compact_with_policy(lg_core::engine::RetentionPolicy {
            max_segments: 1,
            ..policy
        })
        .unwrap();
    assert_eq!(stats.segments_compacted, 1, "one at a time: {stats:?}");
    let stats = engine.compact_with_policy(policy).unwrap();
    assert!((1..3).contains(&stats.segments_compacted), "{stats:?}");
    engine.roll_journal().unwrap();

    // The copies are all live, so the next pass has nothing to do but the
    // segment holding the deletes and purges.
    let mut passes = 0;
    while engine
        .compact_with_policy(policy)
        .unwrap()
        .segments_compacted
        > 0
    {
        engine.roll_journal().unwrap();
        passes += 1;
        assert!(passes < 3, "it keeps rewriting live history");
    }
    for segment in 0..4u8 {
        for i in 0..20u8 {
            let gone = segment == 1 && i < 11;
            let got = read(&engine, &format!("{segment}/{i}"));
            assert_eq!(got, (!gone).then(|| vec![i]), "{segment}/{i}");
        }
    }
}

// ---- replay from any boundary ----

/// Every derived table, rows sorted, as text. Upload sessions and pack
/// locations are node-local rather than journal-derived, so they are left out.
fn dump_index(path: &Path) -> Vec<(String, Vec<String>)> {
    let conn = rusqlite::Connection::open(path).unwrap();
    let mut tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    tables
        .retain(|t| !t.starts_with("session") && !t.starts_with("pack") && t != "sqlite_sequence");
    tables
        .into_iter()
        .map(|table| {
            let mut stmt = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
            let columns = stmt.column_count();
            let mut rows: Vec<String> = stmt
                .query_map([], |row| {
                    let mut out = Vec::with_capacity(columns);
                    for i in 0..columns {
                        let value: rusqlite::types::Value = row.get(i)?;
                        out.push(format!("{value:?}"));
                    }
                    Ok(out.join("|"))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            rows.sort();
            (table, rows)
        })
        .collect()
}

/// Replay the journal at `root` resumed after every record, with a restart
/// and an overlap at the split, and compare each result with one full pass.
fn assert_replay_resumes_anywhere(root: &Path, node: lg_core::NodeId, min_records: usize) {
    let mut records = Vec::new();
    journal::replay::replay(&root.join("journal"), node, 0, |lsn, kind, _, payload| {
        records.push((lsn, journal::Record::decode(kind, payload, lsn)?));
        Ok(())
    })
    .unwrap();
    assert!(
        records.len() >= min_records,
        "too little history to test: {records:?}"
    );

    let scratch = tempfile::tempdir().unwrap();
    let reference = scratch.path().join("reference.db");
    {
        let mut index = lg_core::index::Index::open(&reference).unwrap();
        index.apply_entries(&records).unwrap();
    }
    let expected = dump_index(&reference);

    for split in 0..=records.len() {
        let path = scratch.path().join(format!("split-{split}.db"));
        {
            let mut index = lg_core::index::Index::open(&path).unwrap();
            index.apply_entries(&records[..split]).unwrap();
            // Reopen as a restart would, then replay with an overlap: records
            // at or below the cursor must be no-ops.
            drop(index);
            let mut index = lg_core::index::Index::open(&path).unwrap();
            index
                .apply_entries(&records[split.saturating_sub(3)..])
                .unwrap();
        }
        assert_eq!(
            dump_index(&path),
            expected,
            "replay resumed after {split} records diverged"
        );
    }
}

#[test]
fn replay_resumed_from_any_boundary_matches_one_full_replay() {
    let (tmp, mut engine) = fresh();
    engine.put("a.txt", &b"first"[..]).unwrap();
    engine.put("big.bin", &big(1)[..]).unwrap();
    engine.put("a.txt", &b"second"[..]).unwrap();
    engine.set_config("quota.alice", "4096").unwrap();
    engine
        .put_with_quota_limit("drops/x", &big(2)[..], "drop", Some(1 << 20))
        .unwrap();
    engine.checkpoint().unwrap();
    engine.delete("big.bin").unwrap();
    engine.roll_journal().unwrap();
    engine.restore_with_lsn("big.bin").unwrap();
    engine.delete("a.txt").unwrap();
    engine.purge_with_lsn("a.txt").unwrap();
    engine.put("shared.bin", &big(1)[..]).unwrap();
    engine.delete("drops/x").unwrap();
    engine.roll_journal().unwrap();
    let node = engine.node_id();
    // Full history: commits, versions, quota, deletes, restore, purge.
    assert_replay_resumes_anywhere(tmp.path(), node, 12);

    // Compaction copies live history forward past deletes in later segments
    // and drops the oldest segments, so replay no longer starts at LSN 0.
    engine.compact(0).unwrap();
    engine.put("after.txt", &b"after compaction"[..]).unwrap();
    engine.checkpoint().unwrap();
    drop(engine);
    assert_replay_resumes_anywhere(tmp.path(), node, 5);
}

// ---- group commit ----

#[test]
fn a_group_shares_one_commit_point_and_is_invisible_until_it() {
    let (tmp, mut engine) = fresh();
    let reader = engine.reader();
    engine.begin_group().unwrap();
    assert!(engine.in_group());
    let first = engine.put("same.txt", &b"one"[..]).unwrap();
    // A later commit in the group sees the earlier one.
    let second = engine.put("same.txt", &b"two"[..]).unwrap();
    assert_eq!(second.version, first.version + 1);
    engine.put("big.bin", &big(3)[..]).unwrap();
    assert!(engine.delete("big.bin").unwrap());

    // Nothing is visible to readers before the group's commit point.
    assert!(reader.head("same.txt").unwrap().is_none());
    engine.finish_group().unwrap();
    assert!(!engine.in_group());
    assert_eq!(
        reader.head("same.txt").unwrap().map(|h| h.version),
        Some(second.version)
    );
    assert!(reader.head("big.bin").unwrap().is_none());

    // The delete test: the group is in the journal, whole.
    drop(engine);
    wipe_index(tmp.path());
    let engine = open(tmp.path());
    assert_eq!(read(&engine, "same.txt"), Some(b"two".to_vec()));
    assert_eq!(read(&engine, "big.bin"), None);
}

#[test]
fn maintenance_and_checkpoints_refuse_to_run_inside_a_group() {
    let (_tmp, mut engine) = fresh();
    engine.put("a.txt", &b"a"[..]).unwrap();
    engine.begin_group().unwrap();
    engine.put("b.txt", &b"b"[..]).unwrap();
    assert!(matches!(
        engine.collect_garbage(u64::MAX),
        Err(Error::InsideGroup { .. })
    ));
    assert!(matches!(engine.compact(0), Err(Error::InsideGroup { .. })));
    assert!(matches!(
        engine.checkpoint(),
        Err(Error::InsideGroup { .. })
    ));
    engine.finish_group().unwrap();
    engine.checkpoint().unwrap();
    assert_eq!(read(&engine, "b.txt"), Some(b"b".to_vec()));
}

#[test]
fn a_failed_apply_inside_a_group_stops_the_group_without_skipping_it() {
    let (tmp, mut engine) = fresh();
    engine.put("before.txt", &b"indexed normally"[..]).unwrap();
    break_index_version_inserts(tmp.path());

    engine.begin_group().unwrap();
    let err = engine.put("durable.txt", &b"journaled"[..]).unwrap_err();
    assert!(matches!(err, Error::IndexBehind { .. }), "{err:?}");
    // Its record is appended and goes down with the group's sync, so later
    // commits in the group are refused rather than applied past it.
    let next = engine.next_lsn();
    let err = engine.set_config("probe", "1").unwrap_err();
    assert!(matches!(err, Error::IndexStale { .. }), "{err:?}");
    assert_eq!(engine.next_lsn(), next);
    engine.finish_group().unwrap();

    repair_index_version_inserts(tmp.path());
    engine.put("after.txt", &b"next"[..]).unwrap();
    assert_eq!(read(&engine, "durable.txt"), Some(b"journaled".to_vec()));
    assert_eq!(read(&engine, "after.txt"), Some(b"next".to_vec()));
}

#[test]
fn a_group_left_open_is_finished_before_the_next_begins() {
    let (tmp, mut engine) = fresh();
    engine.begin_group().unwrap();
    engine.put("left.txt", &b"open"[..]).unwrap();
    // A caller that never finished: the next group finishes it first.
    engine.begin_group().unwrap();
    engine.put("next.txt", &b"next"[..]).unwrap();
    engine.finish_group().unwrap();
    assert_eq!(read(&engine, "left.txt"), Some(b"open".to_vec()));
    drop(engine);
    wipe_index(tmp.path());
    let engine = open(tmp.path());
    assert_eq!(read(&engine, "left.txt"), Some(b"open".to_vec()));
    assert_eq!(read(&engine, "next.txt"), Some(b"next".to_vec()));
}

/// A preview runs the collection's own selection and changes nothing: the
/// same chunks stay collectable, every blob stays on disk, and a collection
/// afterwards does exactly what the preview reported.
#[test]
fn a_garbage_preview_reports_the_collection_and_changes_nothing() {
    fn blob_files(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().path())
                    .map(|path| if path.is_dir() { blob_files(&path) } else { 1 })
                    .sum()
            })
            .unwrap_or(0)
    }
    let (tmp, mut engine) = fresh();
    let blobs = tmp.path().join("blobs");
    engine.put("doomed", &big(71)[..]).unwrap();
    engine.put("kept", &big(72)[..]).unwrap();
    engine.delete("doomed").unwrap();
    engine.purge_with_lsn("doomed").unwrap();
    let before = blob_files(&blobs);

    let preview = engine.preview_garbage(u64::MAX).unwrap();
    assert!(preview.dry_run);
    assert!(preview.chunks_claimed > 0);
    assert_eq!(preview.blobs_removed, preview.chunks_claimed);
    assert_eq!(blob_files(&blobs), before, "a preview unlinked a blob");
    assert_eq!(engine.preview_garbage(u64::MAX).unwrap(), preview);

    let collected = engine.collect_garbage(u64::MAX).unwrap();
    assert!(!collected.dry_run);
    assert_eq!(collected.chunks_claimed, preview.chunks_claimed);
    assert_eq!(collected.blobs_removed, preview.blobs_removed);
    assert_eq!(
        blob_files(&blobs),
        before - collected.blobs_removed as usize
    );
    assert_eq!(engine.preview_garbage(u64::MAX).unwrap().chunks_claimed, 0);
    assert_eq!(read(&engine, "kept"), Some(big(72)));
}

// ---- derived face data ----

fn face(x: f32) -> lg_core::index::Face {
    lg_core::index::Face {
        rect: [x, 0.25, 0.125, 0.5],
        score: 0.875,
        vec: vec![0.6, -0.8],
    }
}

#[test]
fn faces_are_derived_per_photo_and_never_journaled() {
    let (tmp, mut engine) = fresh();
    let photo = engine.put("a/One.JPG", &big(1)[..]).unwrap().content_hash;
    engine.put("a/copy.jpeg", &big(1)[..]).unwrap();
    let empty = engine.put("two.png", &big(2)[..]).unwrap().content_hash;
    engine.put("notes.txt", &big(3)[..]).unwrap();
    engine.put("jpg", &big(4)[..]).unwrap();

    let reader = engine.reader();
    let pending = |model: &str| reader.unscanned_live_photos(model, 10).unwrap().len();
    assert_eq!(pending("m"), 2, "two distinct photos, copies counted once");
    assert_eq!(reader.faces_for_hash(photo, "m").unwrap(), None);

    let lsn = engine.next_lsn();
    engine
        .put_faces(photo, "m", &[face(0.0), face(0.5)])
        .unwrap();
    engine.put_faces(photo, "m", &[face(0.75)]).unwrap();
    engine.put_faces(empty, "m", &[]).unwrap();
    assert_eq!(engine.next_lsn(), lsn, "faces must not reach the journal");

    // A second write replaces the first, and "nobody found" is remembered.
    let stored = reader.faces_for_hash(photo, "m").unwrap();
    assert_eq!(stored, Some(vec![face(0.75)]));
    assert_eq!(reader.faces_for_hash(empty, "m").unwrap(), Some(vec![]));
    let stats = reader.face_stats("m").unwrap();
    assert_eq!((stats.scanned, stats.photos, stats.faces), (2, 2, 1));
    assert_eq!(pending("m"), 0);
    assert_eq!(pending("other-model"), 2, "models are independent");

    // The delete test: faces are lost with the index and simply rescanned.
    // Windows cannot delete the index while a reader still has it open.
    drop((reader, engine));
    wipe_index(tmp.path());
    assert!(!tmp.path().join("index.db").exists());
    let engine = open(tmp.path());
    let reader = engine.reader();
    assert_eq!(reader.faces_for_hash(photo, "m").unwrap(), None);
    assert_eq!(reader.unscanned_live_photos("m", 10).unwrap().len(), 2);
}

#[test]
fn faces_do_not_outlive_the_last_live_copy_of_a_photo() {
    let (_tmp, mut engine) = fresh();
    let prune = |engine: &mut TestEngine| {
        let dead = engine.reader().dead_faces().unwrap();
        engine.prune_faces(&dead.photos).unwrap()
    };
    let hash = engine.put("one.jpg", &big(1)[..]).unwrap().content_hash;
    engine.put("copy.jpg", &big(1)[..]).unwrap();
    assert_eq!(prune(&mut engine), 0);
    engine.put_faces(hash, "m", &[face(0.0)]).unwrap();
    engine.put_faces(hash, "old-model", &[face(0.0)]).unwrap();

    engine.delete("one.jpg").unwrap();
    assert_eq!(prune(&mut engine), 0, "a live copy remains");
    engine.delete("copy.jpg").unwrap();
    assert_eq!(prune(&mut engine), 2, "every model is pruned");
    assert_eq!(engine.reader().faces_for_hash(hash, "m").unwrap(), None);

    // The photo comes back after the search for dead faces, before the deletion.
    engine.put_faces(hash, "m", &[face(0.0)]).unwrap();
    let dead = engine.reader().dead_faces().unwrap();
    assert_eq!(dead.photos, [hash]);
    engine.put("again.jpg", &big(1)[..]).unwrap();
    assert_eq!(engine.prune_faces(&dead.photos).unwrap(), 0);
    assert_eq!(engine.reader().face_stats("m").unwrap().faces, 1);
    assert_eq!(engine.clear_faces("m").unwrap(), 1);
    assert_eq!(engine.reader().face_stats("m").unwrap().faces, 0);
}

#[test]
fn person_matches_go_with_their_own_accounts_copy() {
    let (_tmp, mut engine) = fresh();
    let hash = engine.put("users/a/x.jpg", &big(1)[..]).unwrap();
    let hash = hash.content_hash;
    engine.put("users/b/y.jpg", &big(1)[..]).unwrap();
    engine.put_faces(hash, "m", &[face(0.0)]).unwrap();
    let found = lg_core::index::FaceMatch {
        content_hash: hash,
        seq: 0,
        score: 0.9,
    };
    for owner in ["users/a/", "users/b/"] {
        engine
            .put_photo_matches(owner, "m", &[hash], &[("p".to_string(), found)])
            .unwrap();
    }
    let reader = engine.reader();
    let matches = |owner: &str| reader.person_matches(owner, "m", "p").unwrap().len();
    assert_eq!(reader.dead_faces().unwrap(), Default::default());

    engine.delete("users/a/x.jpg").unwrap();
    let dead = reader.dead_faces().unwrap();
    assert!(dead.photos.is_empty(), "the other account still has it");
    assert_eq!(dead.matches, [("users/a/".to_string(), hash)]);
    engine.put("users/a/z.jpg", &big(1)[..]).unwrap();
    engine.prune_face_matches(&dead.matches).unwrap();
    assert_eq!(matches("users/a/"), 1, "live again before the deletion");

    engine.delete("users/a/z.jpg").unwrap();
    let dead = reader.dead_faces().unwrap();
    engine.prune_face_matches(&dead.matches).unwrap();
    assert_eq!((matches("users/a/"), matches("users/b/")), (0, 1));
    assert_eq!(reader.dead_faces().unwrap(), Default::default());
}

// ---- derived photo dates ----

#[test]
fn photo_dates_are_derived_per_photo_and_never_journaled() {
    let (tmp, mut engine) = fresh();
    let dated = engine.put("a/One.JPG", &big(1)[..]).unwrap().content_hash;
    engine.put("a/copy.jpeg", &big(1)[..]).unwrap();
    let plain = engine.put("two.png", &big(2)[..]).unwrap().content_hash;
    engine.put("notes.txt", &big(3)[..]).unwrap();

    let reader = engine.reader();
    let names = |reader: &lg_core::EngineReader, from| -> Vec<(String, u64)> {
        let photos = reader.undated_photos(from, 10).unwrap().into_iter();
        photos.map(|photo| (photo.name, photo.lsn)).collect()
    };
    let all = names(&reader, 0);
    let listed: Vec<_> = all.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(listed, ["a/One.JPG", "a/copy.jpeg", "two.png"]);
    assert_eq!(
        names(&reader, all[1].1),
        all[1..],
        "from a journal position"
    );
    assert_eq!(names(&reader, all[2].1 + 1), []);
    assert!(reader.photo_dates(&[dated, plain]).unwrap().is_empty());

    let lsn = engine.next_lsn();
    let taken = Some("2019-07-04T18:30:05".to_string());
    engine
        .put_photo_dates(&[(dated, taken.clone()), (plain, None)])
        .unwrap();
    assert_eq!(engine.next_lsn(), lsn, "dates must not reach the journal");
    assert_eq!(names(&reader, 0), [], "one without a date is not reread");
    let dates = reader.photo_dates(&[dated, plain]).unwrap();
    assert_eq!((&dates[&dated], &dates[&plain]), (&taken, &None));

    // The delete test: dates are lost with the index and simply reread.
    drop((reader, engine));
    wipe_index(tmp.path());
    let engine = open(tmp.path());
    let reader = engine.reader();
    assert!(reader.photo_dates(&[dated, plain]).unwrap().is_empty());
    assert_eq!(names(&reader, 0), all);
}

#[test]
fn photo_dates_last_as_long_as_any_version_of_the_photo() {
    let (_tmp, mut engine) = fresh();
    let hash = engine.put("one.jpg", &big(1)[..]).unwrap().content_hash;
    engine.put_photo_dates(&[(hash, None)]).unwrap();
    engine.delete("one.jpg").unwrap();
    let reader = engine.reader();
    assert!(
        reader.dead_photo_dates().unwrap().is_empty(),
        "in the trash"
    );

    engine.purge_with_lsn("one.jpg").unwrap();
    assert_eq!(reader.dead_photo_dates().unwrap(), [hash]);
    // The photo comes back after the search, before the deletion.
    engine.put("again.jpg", &big(1)[..]).unwrap();
    engine.prune_photo_dates(&[hash]).unwrap();
    assert_eq!(reader.photo_dates(&[hash]).unwrap().len(), 1);

    engine.delete("again.jpg").unwrap();
    engine.purge_with_lsn("again.jpg").unwrap();
    engine.prune_photo_dates(&[hash]).unwrap();
    assert!(reader.photo_dates(&[hash]).unwrap().is_empty());
}

// ---- newest first ----

/// Names under `prefix`, newest first, read `limit` at a time.
fn newest(reader: &lg_core::EngineReader, prefix: &str, limit: usize) -> Vec<String> {
    let mut names = Vec::new();
    let mut cursor = ListCursor::Newest(None);
    loop {
        let page = reader.list_page(prefix, &cursor, limit).unwrap();
        assert!(page.len() <= limit);
        let Some(last) = page.last() else {
            return names;
        };
        cursor = cursor.after(last);
        names.extend(page.into_iter().map(|item| item.version.name));
        assert!(names.len() < 100, "paging must end");
    }
}

#[test]
fn newest_first_follows_dates_uploads_and_removals() {
    let (tmp, mut engine) = fresh();
    let mut put = |name: &str, seed: u8, taken: Option<&str>| {
        let hash = engine.put(name, &big(seed)[..]).unwrap().content_hash;
        let taken = taken.map(str::to_string);
        engine.put_photo_dates(&[(hash, taken)]).unwrap();
        // Uploads are ordered by the millisecond.
        std::thread::sleep(Duration::from_millis(3));
    };
    put("users/a/upload-1.jpg", 1, None);
    put("users/a/2010.jpg", 2, Some("2010-05-01T12:00:00"));
    put("users/a/1931.jpg", 3, Some("1931-05-01T12:00:00"));
    put("users/b/theirs.jpg", 4, Some("2015-05-01T12:00:00"));
    put("users/a/same-b.jpg", 5, Some("2012-01-01T00:00:00"));
    put("users/a/same-a.jpg", 6, Some("2012-01-01T00:00:00"));
    put("users/a/upload-2.jpg", 7, None);
    put("no-account.jpg", 8, Some("2014-05-01T12:00:00"));

    let own = |names: &[&str]| -> Vec<String> {
        let names = names.iter();
        names.map(|name| format!("users/a/{name}.jpg")).collect()
    };
    let reader = engine.reader();
    let expected = own(&["upload-2", "upload-1", "same-a", "same-b", "2010", "1931"]);
    for limit in [1, 2, 3, 50] {
        assert_eq!(newest(&reader, "users/a/", limit), expected, "{limit}");
    }
    assert_eq!(
        newest(&reader, "users/a/same", 1),
        own(&["same-a", "same-b"])
    );
    assert_eq!(newest(&reader, "users/b/", 1), ["users/b/theirs.jpg"]);
    // Without an account, everything on the node.
    let all = newest(&reader, "", 3);
    assert_eq!(all.len(), 8);
    assert_eq!(all[2..4], ["users/b/theirs.jpg", "no-account.jpg"]);
    // By name, the pages are the ones of `list_details`.
    let by_name = reader
        .list_page("users/a/", &ListCursor::Name(None), 50)
        .unwrap();
    let by_name: Vec<_> = by_name.into_iter().map(|item| item.version).collect();
    assert_eq!(by_name, reader.list_details("users/a/", None, 50).unwrap());

    // An overwrite counts from its own content; a restore returns to its place.
    engine.put("users/a/2010.jpg", &big(9)[..]).unwrap();
    engine.delete("users/a/same-a.jpg").unwrap();
    let changed = own(&["2010", "upload-2", "upload-1", "same-b", "1931"]);
    assert_eq!(newest(&reader, "users/a/", 2), changed);
    engine.restore_with_lsn("users/a/same-a.jpg").unwrap();
    let restored = own(&["2010", "upload-2", "upload-1", "same-a", "same-b", "1931"]);
    assert_eq!(newest(&reader, "users/a/", 2), restored);

    // The delete test: upload dates until the photos are read again.
    drop((reader, engine));
    wipe_index(tmp.path());
    let mut engine = open(tmp.path());
    let reader = engine.reader();
    let uploads = own(&["2010", "upload-2", "same-a", "same-b", "1931", "upload-1"]);
    assert_eq!(newest(&reader, "users/a/", 2), uploads);
    let taken = |seed: u8, date: &str| (Blake3::of(&big(seed)), Some(date.to_string()));
    engine
        .put_photo_dates(&[
            taken(3, "1931-05-01T12:00:00"),
            taken(5, "2012-01-01T00:00:00"),
            taken(6, "2012-01-01T00:00:00"),
        ])
        .unwrap();
    assert_eq!(newest(&reader, "users/a/", 2), restored);
}

#[test]
fn an_index_from_an_older_version_is_put_in_date_order() {
    let (tmp, mut engine) = fresh();
    let old = engine.put("users/a/old.jpg", &big(1)[..]).unwrap();
    engine.put("users/a/new.jpg", &big(2)[..]).unwrap();
    let date = Some("2010-05-01T12:00:00".to_string());
    engine.put_photo_dates(&[(old.content_hash, date)]).unwrap();
    drop(engine);
    let expected = ["users/a/new.jpg", "users/a/old.jpg"];

    let missing = "DROP INDEX idx_names_newest; ALTER TABLE names DROP COLUMN sort_at;";
    // Going back to an older version leaves the column, but nothing fills it in.
    let stale = "UPDATE names SET sort_at = 0;";
    for older in [missing, stale] {
        let index = rusqlite::Connection::open(tmp.path().join("index.db")).unwrap();
        index.execute_batch(older).unwrap();
        index.pragma_update(None, "user_version", 3).unwrap();
        drop(index);
        for _ in 0..2 {
            let engine = open(tmp.path());
            assert_eq!(newest(&engine.reader(), "users/a/", 1), expected, "{older}");
        }
    }
}

// ---- overwritten versions ----

/// `(version, superseded at, bytes beyond the next version)`, as stored.
type OldRow = (String, i64, i64, i64);

fn old_rows(root: &Path) -> Vec<OldRow> {
    rusqlite::Connection::open(root.join("index.db"))
        .unwrap()
        .prepare(
            "SELECT name, version, superseded_at, extra_bytes FROM old_versions
             ORDER BY name, version",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn read_version(engine: &TestEngine, name: &str, version: u64) -> Option<Vec<u8>> {
    let plan = engine.reader().read_plan_of(name, version).unwrap()?;
    let mut out = Vec::new();
    engine.blob_reader().stream(&plan, &mut out).unwrap();
    Some(out)
}

#[test]
fn an_overwritten_version_can_be_read_and_made_current_again() {
    let (tmp, mut engine) = fresh();
    for seed in [1, 2, 2, 3] {
        engine.put("doc", &big(seed)[..]).unwrap();
    }
    engine.put("other", &big(9)[..]).unwrap();

    let old = engine.reader().old_versions("doc", None, 10).unwrap();
    let versions: Vec<u64> = old.iter().map(|old| old.version.version).collect();
    assert_eq!(versions, [3, 2, 1]);
    for old in &old {
        assert!(old.superseded_at_unix_ms >= old.version.created_at_unix_ms);
    }
    assert_eq!(read_version(&engine, "doc", 1).unwrap(), big(1));
    assert_eq!(read_version(&engine, "doc", 4).unwrap(), big(3), "the head");
    assert_eq!(read_version(&engine, "doc", 5), None);
    // Saving the same content again adds nothing, so only one of the two
    // versions holding it counts.
    let size = big(1).len() as u64;
    assert_eq!(engine.reader().old_version_usage("").unwrap(), 2 * size);
    assert_eq!(engine.index().logical_usage("").unwrap(), 2 * size);

    let restored = engine.restore_version("doc", 1).unwrap().unwrap();
    assert_eq!(restored.version, 5);
    assert_eq!(read(&engine, "doc").unwrap(), big(1));
    assert_eq!(read_version(&engine, "doc", 4).unwrap(), big(3), "undoable");
    assert!(engine.restore_version("doc", 5).unwrap().is_none());
    assert!(engine.restore_version("doc", 9).unwrap().is_none());
    assert!(engine.restore_version("nothing", 1).unwrap().is_none());

    // The retry key belongs to the upload that used it, not to a restore.
    engine.put_idempotent("keyed", "key", &big(5)[..]).unwrap();
    engine.put("keyed", &big(6)[..]).unwrap();
    engine.restore_version("keyed", 1).unwrap().unwrap();
    let again = engine.idempotent_commit("keyed", "key").unwrap().unwrap();
    assert_eq!(again.version, 1);

    let rows = old_rows(tmp.path());
    drop(engine);
    wipe_index(tmp.path());
    let engine = open(tmp.path());
    assert_eq!(old_rows(tmp.path()), rows);
    assert_eq!(read_version(&engine, "doc", 2).unwrap(), big(2));
}

/// The disk a replaced version used comes back 30 days after it was replaced,
/// and nothing anybody can still reach goes with it.
#[test]
fn overwritten_versions_expire_and_their_space_is_reclaimed() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    let with_grace = || EngineConfig {
        gc_grace: EngineConfig::default().gc_grace,
        ..config()
    };
    let (mut engine, _) = Engine::open(tmp.path(), PlatformDurability, with_grace()).unwrap();
    engine.put("doc", &big(1)[..]).unwrap();
    engine.put("doc", &big(2)[..]).unwrap();
    engine.put("doc", &big(3)[..]).unwrap();
    engine.put("copy", &big(2)[..]).unwrap(); // the same bytes as version 2
    engine.put("trashed", &big(1)[..]).unwrap(); // the same bytes as version 1
    let replaced = engine.reader().old_versions("doc", None, 1).unwrap()[0].superseded_at_unix_ms;
    let expiry = replaced + OLD_VERSION_RETENTION.as_millis() as u64;
    let first = engine.reader().old_versions("doc", Some(2), 1).unwrap()[0].superseded_at_unix_ms;

    assert_eq!(engine.purge_expired_with_lsn(first).unwrap(), None);
    std::thread::sleep(Duration::from_millis(5));
    engine.delete("trashed").unwrap();
    engine.purge_expired_with_lsn(expiry).unwrap().unwrap();
    assert_eq!(engine.purge_expired_with_lsn(expiry).unwrap(), None);
    assert!(engine
        .reader()
        .old_versions("doc", None, 9)
        .unwrap()
        .is_empty());

    assert_eq!(
        engine.collect_garbage(expiry).unwrap().blobs_removed,
        0,
        "every chunk is still reachable, one of them only through Trash"
    );
    engine.restore_with_lsn("trashed").unwrap().unwrap();
    engine.delete("trashed").unwrap();
    engine.purge_with_lsn("trashed").unwrap().unwrap();
    engine.delete("copy").unwrap();
    let later = expiry + 2 * TRASH_RETENTION.as_millis() as u64;
    engine.purge_expired_with_lsn(later).unwrap();
    assert_eq!(engine.collect_garbage(later).unwrap().blobs_removed, 2);
    assert_eq!(read(&engine, "doc").unwrap(), big(3));

    // Nothing else holds these, so the grace period that ran while they were
    // kept is all there is to wait for.
    engine.put("lone", &big(7)[..]).unwrap();
    engine.put("lone", &big(8)[..]).unwrap();
    let replaced = engine.reader().old_versions("lone", None, 1).unwrap()[0].superseded_at_unix_ms;
    let expiry = replaced + OLD_VERSION_RETENTION.as_millis() as u64;
    engine.purge_expired_with_lsn(expiry).unwrap().unwrap();
    assert_eq!(engine.collect_garbage(expiry).unwrap().blobs_removed, 1);

    drop(engine);
    wipe_index(tmp.path());
    let engine = open(tmp.path());
    assert_eq!(read(&engine, "doc").unwrap(), big(3));
    assert_eq!(read(&engine, "lone").unwrap(), big(8));
    assert!(old_rows(tmp.path()).is_empty());
    assert!(engine.scrub().unwrap().is_clean());
}

#[test]
fn old_versions_give_way_longest_replaced_first() {
    let (_tmp, mut engine) = fresh();
    let size = big(0).len() as u64;
    for round in 0..3u8 {
        for name in ["u/a", "u/b", "v/a"] {
            engine
                .put(name, &big(round * 16 + name.as_bytes()[2])[..])
                .unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let left = |engine: &TestEngine, name: &str| -> Vec<u64> {
        let old = engine.reader().old_versions(name, None, 9).unwrap();
        old.iter().map(|old| old.version.version).collect()
    };
    assert_eq!(engine.trim_old_versions("u/", 4 * size).unwrap(), None);
    while engine.trim_old_versions("u/", 2 * size).unwrap().is_some() {}
    assert_eq!(left(&engine, "u/a"), [2]);
    assert_eq!(left(&engine, "u/b"), [2]);
    assert_eq!(
        left(&engine, "v/a"),
        [2, 1],
        "another owner's are untouched"
    );
    while engine.trim_old_versions("u/", 0).unwrap().is_some() {}
    assert!(left(&engine, "u/a").is_empty() && left(&engine, "u/b").is_empty());
    assert!(read(&engine, "u/a").is_some(), "the current version stays");

    assert!(engine.purge_old_versions("v/a", Some(3)).unwrap().is_none());
    assert!(engine.purge_old_versions("v/a", Some(1)).unwrap().is_some());
    assert_eq!(left(&engine, "v/a"), [2]);
    assert!(engine.purge_old_versions("v/a", None).unwrap().is_some());
    assert!(left(&engine, "v/a").is_empty());
}

/// The table is kept up to date a version at a time. Whatever order things
/// happen in, it must say what computing it from nothing would.
#[test]
fn old_versions_are_the_same_after_any_history_and_a_rebuild() {
    let (tmp, mut engine) = fresh();
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut random = |below: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % below
    };
    for step in 0..400 {
        let name = format!("n{}", random(4));
        match random(12) {
            0..=5 => {
                engine.put(&name, &big(random(5) as u8)[..]).unwrap();
            }
            6 => {
                engine.delete(&name).unwrap();
            }
            7 => {
                engine.restore_with_lsn(&name).unwrap();
            }
            8 => {
                let version = random(9) + 1;
                engine.restore_version(&name, version).unwrap();
            }
            9 => {
                let version = random(9) + 1;
                engine.purge_old_versions(&name, Some(version)).unwrap();
            }
            10 => {
                engine.purge_with_lsn(&name).unwrap();
            }
            _ => {
                engine.roll_journal().unwrap();
                engine.compact(0).unwrap();
            }
        }
        if step % 20 == 19 {
            let rows = old_rows(tmp.path());
            let heads = engine.index().list_details("", None, 99).unwrap().len();
            drop(engine);
            wipe_index(tmp.path());
            engine = open(tmp.path());
            assert_eq!(old_rows(tmp.path()), rows, "step {step}");
            assert_eq!(
                engine.index().list_details("", None, 99).unwrap().len(),
                heads
            );
        }
    }
    engine.collect_garbage(u64::MAX).unwrap();
    assert!(engine.scrub().unwrap().is_clean());
}

/// An index from before this table existed, or one an older version wrote to
/// for a while, is brought up to date when it is opened.
#[test]
fn an_older_index_learns_its_overwritten_versions() {
    let (tmp, mut engine) = fresh();
    for seed in [1, 2, 3] {
        engine.put("doc", &big(seed)[..]).unwrap();
    }
    let rows = old_rows(tmp.path());
    assert_eq!(rows.len(), 2);
    drop(engine);
    let conn = rusqlite::Connection::open(tmp.path().join("index.db")).unwrap();
    conn.execute_batch("DROP TABLE old_versions; PRAGMA user_version = 4;")
        .unwrap();
    drop(conn);
    drop(open(tmp.path()));
    assert_eq!(old_rows(tmp.path()), rows);
}

#[test]
fn an_object_with_too_many_chunks_is_refused_while_it_arrives() {
    use lg_core::chunk::{ChunkEngine, FixedChunker};
    use lg_core::durability::NoSyncDurability;
    use lg_core::journal::{Body, ChunkRef, ObjectCommit, Record, MAX_OBJECT_CHUNKS};

    // The most that is accepted still fits in a record, with the longest name.
    let commit = Record::ObjectCommit(ObjectCommit {
        object_id: lg_core::journal::ObjectId([7; 16]),
        name: "n".repeat(1100),
        version: u64::MAX,
        size: u64::from(MAX_OBJECT_CHUNKS) * u64::from(u32::MAX),
        content_hash: Blake3::of(b""),
        body: Body::Chunked(vec![
            ChunkRef {
                hash: Blake3::of(b""),
                len: u32::MAX,
            };
            MAX_OBJECT_CHUNKS as usize
        ]),
        user_meta: vec![("key".repeat(300), "value".repeat(1000))],
        created_at_unix_ms: u64::MAX,
        crypto_scheme: 0,
    });
    assert!(commit.encode().unwrap().len() <= journal::MAX_RECORD_LEN);

    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    let chunks = ChunkEngine::new(FixedChunker::new(8), 4);
    let (mut engine, _) =
        Engine::open_with_chunker(tmp.path(), NoSyncDurability, chunks, config()).unwrap();
    let most = vec![0u8; MAX_OBJECT_CHUNKS as usize * 8];
    engine.put("most", &most[..]).unwrap();
    let more = [&most[..], b"x"].concat();
    assert!(matches!(
        engine.put("more", &more[..]),
        Err(Error::TooManyChunks { .. })
    ));
    assert!(engine.head("more").unwrap().is_none());

    let session = engine.create_upload_session("more").unwrap();
    assert!(matches!(
        engine.stage_upload_chunk(&session, MAX_OBJECT_CHUNKS, &b"x"[..]),
        Err(Error::TooManyChunks { .. })
    ));
}
