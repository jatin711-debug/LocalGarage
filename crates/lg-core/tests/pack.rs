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
