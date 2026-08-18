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
