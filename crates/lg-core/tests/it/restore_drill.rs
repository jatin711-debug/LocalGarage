//! The restore drill: everything an operator does to prove a backup is real,
//! as one test.
//!
//! Write inline, loose multi-chunk, and packed objects with a second version,
//! a Trash entry and a purge; back up; verify the bundle; restore to a new
//! target; reopen; then delete the restored index and staging and reopen
//! again, so the journal alone rebuilds everything; scrub the whole store; and
//! compare every object, its metadata, and Trash with the source at the
//! moment of the backup.
//!
//! `LG_RESTORE_DRILL_TARGET` names a directory for the backup and the restore,
//! so CI can put them on a different filesystem from the source. Without it,
//! both go under the system temporary directory.

use std::io::Cursor;
use std::path::{Path, PathBuf};

use lg_core::backup;
use lg_core::chunk::{ChunkEngine, FixedChunker};
use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_core::index::ObjectVersion;

type DrillEngine = Engine<PlatformDurability, FixedChunker>;

/// Small chunks and a small inline threshold, so a few kilobytes cross every
/// storage form: inline, loose chunks, and packed chunks.
const CHUNK: usize = 8 * 1024;
const INLINE: usize = 512;

fn open(root: &Path) -> DrillEngine {
    let config = EngineConfig {
        free_bytes_floor: 0,
        free_fraction_floor: 0.0,
        ..EngineConfig::default()
    };
    Engine::open_with_chunker(
        root,
        PlatformDurability,
        ChunkEngine::new(FixedChunker::new(CHUNK), INLINE),
        config,
    )
    .unwrap()
    .0
}

fn bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u32).wrapping_mul(2_654_435_761) as u8 ^ seed)
        .collect()
}

/// Every live object's metadata and bytes, and the Trash listing.
#[derive(Debug, PartialEq, Eq)]
struct Contents {
    live: Vec<(ObjectVersion, Vec<u8>)>,
    trash: Vec<ObjectVersion>,
}

fn contents(engine: &DrillEngine) -> Contents {
    let live = engine
        .list_details("", None, usize::MAX)
        .unwrap()
        .into_iter()
        .map(|version| {
            let mut body = Vec::new();
            engine.get(&version.name, &mut body).unwrap().unwrap();
            (version, body)
        })
        .collect();
    let trash = engine.reader().list_trash("", None, usize::MAX).unwrap();
    Contents { live, trash }
}

fn drill_base() -> (tempfile::TempDir, PathBuf) {
    let dir = match std::env::var_os("LG_RESTORE_DRILL_TARGET").filter(|base| !base.is_empty()) {
        Some(base) => {
            std::fs::create_dir_all(&base).unwrap();
            tempfile::tempdir_in(base).unwrap()
        }
        None => tempfile::tempdir().unwrap(),
    };
    let path = dir.path().to_path_buf();
    (dir, path)
}

#[test]
fn backup_verify_restore_rebuild_and_scrub_reproduce_the_store() {
    let source_dir = tempfile::tempdir().unwrap();
    let source = source_dir.path().join("source");
    init(&source).unwrap();
    let mut engine = open(&source);

    // Inline, then a second version of the same name.
    engine
        .put("docs/note.txt", Cursor::new(bytes(100, 1)))
        .unwrap();
    engine
        .put("docs/note.txt", Cursor::new(bytes(200, 2)))
        .unwrap();
    // Loose, spanning several chunks.
    engine
        .put("media/big.bin", Cursor::new(bytes(3 * CHUNK + 123, 3)))
        .unwrap();
    // Small loose chunks, packed below.
    engine
        .put("small/a.bin", Cursor::new(bytes(700, 4)))
        .unwrap();
    engine
        .put("small/b.bin", Cursor::new(bytes(900, 5)))
        .unwrap();
    // A Trash entry, and an object deleted and then purged for good.
    engine
        .put("small/trashed.bin", Cursor::new(bytes(800, 6)))
        .unwrap();
    engine.delete("small/trashed.bin").unwrap();
    engine
        .put("tmp/purged.bin", Cursor::new(bytes(1500, 7)))
        .unwrap();
    engine.delete("tmp/purged.bin").unwrap();
    engine.purge_with_lsn("tmp/purged.bin").unwrap().unwrap();

    let packed = engine.pack_small_blobs(4096).unwrap();
    assert!(packed.blobs_packed >= 2, "{packed:?}");

    let node_id = engine.node_id();
    let expected = contents(&engine);
    assert_eq!(expected.live.len(), 4);
    assert_eq!(expected.trash.len(), 1);

    let (_drill_dir, drill) = drill_base();
    let (bundle, manifest) = backup::create(&mut engine, &drill.join("backups"), "drill").unwrap();
    assert!(manifest.complete);

    // A write after the backup belongs to the source only.
    engine
        .put("after/backup.txt", Cursor::new(bytes(50, 8)))
        .unwrap();
    drop(engine);

    let verified = backup::verify_bundle(&bundle).unwrap();
    assert_eq!(verified.cutoff_lsn, manifest.cutoff_lsn);

    let target = drill.join("restored");
    backup::restore(&bundle, &target, PlatformDurability).unwrap();

    // First open: replay into a fresh index, as a restored node would.
    let restored = open(&target);
    assert_eq!(restored.node_id(), node_id);
    assert_eq!(contents(&restored), expected);
    drop(restored);

    // The delete test on the restored node: lose the index and staging and
    // rebuild everything from the restored journal alone.
    for suffix in ["", "-wal", "-shm"] {
        let path = target.join(format!("index.db{suffix}"));
        if path.exists() {
            std::fs::remove_file(path).unwrap();
        }
    }
    if target.join("staging").exists() {
        std::fs::remove_dir_all(target.join("staging")).unwrap();
    }
    let restored = open(&target);

    let scrub = restored.scrub().unwrap();
    assert!(scrub.is_clean(), "{scrub:?}");
    assert!(scrub.missing.is_empty(), "{scrub:?}");
    assert!(scrub.strays.is_empty(), "{scrub:?}");
    assert!(scrub.blobs_checked > 0, "loose chunks were not exercised");
    assert!(
        scrub.packed_blobs_checked > 0,
        "packed chunks were not exercised"
    );
    assert!(scrub.inline_checked > 0, "inline bodies were not exercised");

    assert_eq!(contents(&restored), expected);
    assert!(restored.head("after/backup.txt").unwrap().is_none());
    assert!(restored.head("tmp/purged.bin").unwrap().is_none());

    // And the restored node takes writes.
    let mut restored = restored;
    restored
        .put("after/restore.txt", Cursor::new(bytes(64, 9)))
        .unwrap();
    let mut body = Vec::new();
    restored.get("after/restore.txt", &mut body).unwrap();
    assert_eq!(body, bytes(64, 9));
}
