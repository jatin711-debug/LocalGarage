use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use tempfile::TempDir;

fn fresh() -> (
    TempDir,
    Engine<PlatformDurability, lg_core::chunk::FixedChunker>,
) {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    let (engine, _) =
        Engine::open(tmp.path(), PlatformDurability, EngineConfig::default()).unwrap();
    (tmp, engine)
}

#[test]
fn small_blob_packing_and_verified_reading() {
    let (_tmp, mut engine) = fresh();

    // Create 3 objects of various sizes
    let data1 = vec![1u8; 50_000]; // 50 KB
    let data2 = vec![2u8; 80_000]; // 80 KB
    let data3 = vec![3u8; 120_000]; // 120 KB

    engine.put("file1.bin", &data1[..]).unwrap();
    engine.put("file2.bin", &data2[..]).unwrap();
    engine.put("file3.bin", &data3[..]).unwrap();

    // Verify initial loose reading
    let mut read1 = Vec::new();
    engine.get("file1.bin", &mut read1).unwrap();
    assert_eq!(read1, data1);

    // Pack all small blobs <= 256 KB
    let stats = engine.pack_small_blobs(256 * 1024).unwrap();
    assert_eq!(stats.blobs_packed, 3);
    assert_eq!(stats.packs_created, 1);
    assert_eq!(stats.bytes_packed, 50_000 + 80_000 + 120_000);

    // Verify reading from packfile
    let mut out1 = Vec::new();
    let mut out2 = Vec::new();
    let mut out3 = Vec::new();

    engine.get("file1.bin", &mut out1).unwrap();
    engine.get("file2.bin", &mut out2).unwrap();
    engine.get("file3.bin", &mut out3).unwrap();

    assert_eq!(out1, data1);
    assert_eq!(out2, data2);
    assert_eq!(out3, data3);

    // Verify range reading from packed container
    let mut range_out = Vec::new();
    engine
        .get_range("file2.bin", 10, 20, &mut range_out)
        .unwrap();
    assert_eq!(range_out, vec![2u8; 11]);
}

#[test]
fn packed_orphans_are_collected_without_harming_sessions_or_trash() {
    let (_tmp, mut engine) = fresh();
    let trash = vec![21; 50_000];
    engine.put("trash", &trash[..]).unwrap();
    engine.delete("trash").unwrap();
    let active = engine.create_upload_session("active").unwrap();
    let active_data = vec![22; 70_000];
    engine
        .stage_upload_chunk(&active, 0, &active_data[..])
        .unwrap();
    let aborted = engine.create_upload_session("aborted").unwrap();
    let (orphan, _) = engine
        .stage_upload_chunk(&aborted, 0, &vec![23; 80_000][..])
        .unwrap();
    engine.abort_upload_session(&aborted).unwrap();
    assert_eq!(engine.pack_small_blobs(100_000).unwrap().blobs_packed, 3);
    assert_eq!(engine.collect_garbage(0).unwrap().chunks_claimed, 0);
    let stats = engine.collect_garbage(u64::MAX).unwrap();
    assert_eq!(stats.packed_blobs_removed, 1);
    assert!(!engine.verify_blob(&orphan).unwrap());
    engine.commit_upload_session(&active, Vec::new()).unwrap();
    assert!(engine.restore_with_lsn("trash").unwrap().is_some());
    for (name, expected) in [("trash", trash), ("active", active_data)] {
        let mut bytes = Vec::new();
        engine.get(name, &mut bytes).unwrap().unwrap();
        assert_eq!(bytes, expected);
    }
}

#[test]
fn packed_blobs_survive_the_delete_test() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    init(&root).unwrap();

    let data = vec![7u8; 200_000];
    {
        let (mut e, _) = Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
        e.put("doc", &data[..]).unwrap();
        e.pack_small_blobs(1024 * 1024).unwrap();
        let mut out = Vec::new();
        e.get("doc", &mut out).unwrap();
        assert_eq!(out, data, "readable before rebuild");
    }

    // THE DELETE TEST: nuke index.db and rebuild from journal and on-disk packs
    let (e, _) = Engine::rebuild_index(&root, PlatformDurability, EngineConfig::default()).unwrap();
    let mut out = Vec::new();
    match e.get("doc", &mut out) {
        Ok(_) => assert_eq!(out, data, "100% readable after index rebuild"),
        Err(err) => panic!("DATA LOST after index rebuild: {err}"),
    }
}

#[test]
fn pack_gc_and_compaction_reclaims_dead_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    init(&root).unwrap();

    let data1 = vec![1u8; 100_000];
    let data2 = vec![2u8; 100_000];

    let (mut e, _) = Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
    e.put("doc1", &data1[..]).unwrap();
    e.put("doc2", &data2[..]).unwrap();
    e.pack_small_blobs(1024 * 1024).unwrap();

    let packs_dir = root.join("blobs").join("packs");
    let size_before: u64 = std::fs::read_dir(&packs_dir)
        .unwrap()
        .map(|entry| entry.unwrap().metadata().unwrap().len())
        .sum();
    assert!(size_before >= 200_000, "Two 100KB blobs stored in packs");

    // Delete doc1
    e.delete("doc1").unwrap();
    e.purge_with_lsn("doc1").unwrap();

    // Run GC past the grace cutoff - collect_garbage automatically compacts fragmented packs
    let stats = e.collect_garbage(u64::MAX).unwrap();
    assert_eq!(stats.packed_blobs_removed, 1, "GC unlinks pack index entry");

    let size_after: u64 = std::fs::read_dir(&packs_dir)
        .unwrap()
        .map(|entry| entry.unwrap().metadata().unwrap().len())
        .sum();
    assert!(
        size_after < size_before,
        "On-disk pack files must shrink after GC + compaction (was {size_before}, now {size_after})"
    );
    assert!((100_000..=101_000).contains(&size_after));

    // doc2 is still perfectly readable
    let mut out2 = Vec::new();
    e.get("doc2", &mut out2).unwrap();
    assert_eq!(out2, data2);

    // doc1 is gone
    let mut out1 = Vec::new();
    assert_eq!(e.get("doc1", &mut out1).unwrap(), None);
}

#[test]
fn packed_corruption_is_reported_and_repaired() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    init(&root).unwrap();

    let data = vec![9u8; 200_000];
    let (mut engine, _) = Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
    engine.put("damaged", &data[..]).unwrap();
    let hash = lg_core::Blake3::of(&data);
    engine.pack_small_blobs(1024 * 1024).unwrap();

    let pack_path = std::fs::read_dir(root.join("blobs").join("packs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut pack_bytes = std::fs::read(&pack_path).unwrap();
    pack_bytes[lg_core::pack::PACK_HEADER_LEN] ^= 0xff;
    std::fs::write(&pack_path, pack_bytes).unwrap();

    let report = engine.scrub().unwrap();
    assert!(report.packed_corrupt.contains(&hash));

    let mut out = Vec::new();
    assert!(engine.get("damaged", &mut out).is_err());

    engine.repair_blob(&hash, &data).unwrap();
    let mut repaired = Vec::new();
    engine.get("damaged", &mut repaired).unwrap();
    assert_eq!(repaired, data);
    assert!(engine.scrub().unwrap().packed_corrupt.is_empty());
}

/// The pack directory sits beside the loose fan-out. A healthy pack is not a
/// stray, and a store holding only packed payloads scrubs clean.
#[test]
fn a_healthy_pack_scrubs_clean() {
    let (_tmp, mut engine) = fresh();
    let data = vec![4u8; 8192];
    engine.put("packed", &data[..]).unwrap();
    engine.pack_small_blobs(1024 * 1024).unwrap();

    let report = engine.scrub().unwrap();
    assert!(report.strays.is_empty(), "strays: {:?}", report.strays);
    assert_eq!(report.packed_blobs_checked, 1);
    assert_eq!(report.referenced_chunks_checked, 1);
    assert!(report.missing.is_empty());
    assert!(report.is_clean(), "{report:?}");
}

/// Verifying the files that exist is only half of the invariant. A chunk a
/// retained manifest needs that exists nowhere must fail the scrub, live or
/// in Trash, so restore cannot certify a vault with an unreadable object.
#[test]
fn a_missing_referenced_chunk_fails_the_scrub() {
    let (tmp, mut engine) = fresh();
    let data = vec![5u8; 8192];
    engine.put("live", &data[..]).unwrap();
    let trashed = vec![6u8; 8192];
    engine.put("trashed", &trashed[..]).unwrap();
    engine.delete("trashed").unwrap();

    for payload in [&data, &trashed] {
        let hash = lg_core::Blake3::of(payload);
        let hex = hash.to_hex();
        let path = tmp
            .path()
            .join("blobs")
            .join(&hex[0..2])
            .join(&hex[2..4])
            .join(&hex);
        std::fs::remove_file(&path).unwrap();
    }

    let report = engine.scrub().unwrap();
    assert_eq!(report.blobs_checked, 0);
    assert_eq!(report.missing.len(), 2);
    assert!(report.missing.contains(&lg_core::Blake3::of(&data)));
    assert!(report.missing.contains(&lg_core::Blake3::of(&trashed)));
    assert!(!report.is_clean());
}

/// Scrub also proves inline bodies cached in the index against the manifest
/// hash, so a damaged copy is reported instead of the vault looking clean.
#[test]
fn a_damaged_inline_body_fails_the_scrub() {
    let (tmp, mut engine) = fresh();
    engine.put("pet", &b"cat"[..]).unwrap();
    assert!(engine.scrub().unwrap().is_clean());
    drop(engine);
    {
        let conn = rusqlite::Connection::open(tmp.path().join("index.db")).unwrap();
        conn.execute(
            "UPDATE object_versions SET inline_body = ?1 WHERE name = 'pet'",
            [b"bat".to_vec()],
        )
        .unwrap();
    }
    let (engine, _) = Engine::<PlatformDurability, lg_core::chunk::FixedChunker>::open(
        tmp.path(),
        PlatformDurability,
        EngineConfig::default(),
    )
    .unwrap();
    let report = engine.scrub().unwrap();
    assert_eq!(report.inline_checked, 1);
    assert_eq!(report.inline_corrupt.len(), 1);
    assert!(!report.is_clean());
}

/// Damage near the front of a pack must not hide the intact entries after it
/// when the index is rebuilt: every entry is self-verifying, so the scan
/// resynchronizes on the next entry that verifies.
#[test]
fn damage_to_one_pack_entry_does_not_hide_later_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    init(&root).unwrap();
    let first = vec![1u8; 8192];
    let second = vec![2u8; 8192];
    {
        let (mut engine, _) =
            Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
        engine.put("first", &first[..]).unwrap();
        engine.put("second", &second[..]).unwrap();
        let stats = engine.pack_small_blobs(1024 * 1024).unwrap();
        assert_eq!(stats.blobs_packed, 2);
    }
    let pack_path = std::fs::read_dir(root.join("blobs").join("packs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    {
        // Break the magic of the first entry, whichever payload it holds.
        let mut bytes = std::fs::read(&pack_path).unwrap();
        bytes[0] ^= 0xff;
        std::fs::write(&pack_path, bytes).unwrap();
    }
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(root.join(format!("index.db{suffix}")));
    }

    let (engine, recovery) = Engine::<PlatformDurability, lg_core::chunk::FixedChunker>::open(
        &root,
        PlatformDurability,
        EngineConfig::default(),
    )
    .unwrap();
    assert_eq!(recovery.pack_damage.len(), 1);
    assert_eq!(recovery.pack_damage[0].offset, 0);

    let readable: Vec<_> = ["first", "second"]
        .into_iter()
        .filter(|name| {
            let mut out = Vec::new();
            engine.get(name, &mut out).is_ok_and(|n| n.is_some())
        })
        .collect();
    assert_eq!(readable.len(), 1, "the intact entry stays reachable");
    let report = engine.scrub().unwrap();
    assert_eq!(
        report.missing.len(),
        1,
        "the damaged one is reported missing"
    );
}

/// Re-uploading content whose only copy is packed deduplicates against the
/// verified pack instead of writing a fresh loose copy.
#[test]
fn a_reupload_of_packed_content_deduplicates() {
    let (tmp, mut engine) = fresh();
    let data = vec![7u8; 8192];
    engine.put("original", &data[..]).unwrap();
    engine.pack_small_blobs(1024 * 1024).unwrap();

    let again = engine.put("copy", &data[..]).unwrap();
    assert!(again.deduplicated);
    let hex = lg_core::Blake3::of(&data).to_hex();
    let loose = tmp
        .path()
        .join("blobs")
        .join(&hex[0..2])
        .join(&hex[2..4])
        .join(&hex);
    assert!(!loose.exists(), "no redundant loose copy was written");
    let mut out = Vec::new();
    engine.get("copy", &mut out).unwrap();
    assert_eq!(out, data);
}

/// A loose copy left beside a verified packed copy (an older re-upload or an
/// interrupted pass) is removed by the next packing pass.
#[test]
fn packing_removes_a_redundant_loose_copy() {
    let (tmp, mut engine) = fresh();
    let data = vec![8u8; 8192];
    engine.put("original", &data[..]).unwrap();
    let hex = lg_core::Blake3::of(&data).to_hex();
    let loose = tmp
        .path()
        .join("blobs")
        .join(&hex[0..2])
        .join(&hex[2..4])
        .join(&hex);
    let saved = std::fs::read(&loose).unwrap();
    engine.pack_small_blobs(1024 * 1024).unwrap();
    assert!(!loose.exists());

    std::fs::write(&loose, &saved).unwrap();
    let stats = engine.pack_small_blobs(1024 * 1024).unwrap();
    assert_eq!(stats.blobs_packed, 0);
    assert!(!loose.exists(), "the redundant loose copy was removed");
    let mut out = Vec::new();
    engine.get("original", &mut out).unwrap();
    assert_eq!(out, data);
}

/// A detached read plan captured while a chunk was loose must still succeed
/// after packing moves the chunk.
#[test]
fn a_detached_plan_survives_packing() {
    let (_tmp, mut engine) = fresh();
    let data = vec![9u8; 8192];
    engine.put("moving", &data[..]).unwrap();
    let plan = engine.read_plan("moving").unwrap().unwrap();
    let reader = engine.blob_reader();

    engine.pack_small_blobs(1024 * 1024).unwrap();

    let mut out = Vec::new();
    reader.stream(&plan, &mut out).unwrap();
    assert_eq!(out, data);
}
