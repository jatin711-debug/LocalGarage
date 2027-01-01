//! Vaults that released versions wrote, as `docs/COMPATIBILITY.md` promises to
//! go on reading them. Never change a file below `fixtures`; when the format of
//! anything in a vault gains something, add a vault of that release.
//!
//! They hold what `lg` stored through its API: two packed objects, one in the
//! journal, one of its own, one that was overwritten and one in Trash. Their
//! index and staging directory are left out, which is the delete test of
//! AGENTS.md as well.

use std::path::{Path, PathBuf};

use lg_core::chunk::FixedChunker;
use lg_core::crypto::{CryptoSuite, MasterKey};
use lg_core::durability::PlatformDurability;
use lg_core::engine::{Engine, EngineConfig};

fn bytes(seed: u64, len: u64) -> Vec<u8> {
    (0..len).map(|i| ((seed + i * i) % 251) as u8).collect()
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn read(
    engine: &Engine<PlatformDurability, FixedChunker>,
    name: &str,
    version: Option<u64>,
) -> Vec<u8> {
    let reader = engine.reader();
    let plan = match version {
        Some(version) => reader.read_plan_of(name, version),
        None => reader.read_plan(name),
    };
    let mut out = Vec::new();
    reader
        .blob_reader()
        .stream(&plan.unwrap().unwrap(), &mut out)
        .unwrap();
    out
}

/// `owner` is the folder of the account that stored the files.
fn read_everything(release: &str, kind: &str, owner: &str, passphrase: Option<&str>) {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(release)
        .join(kind);
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    copy(&fixture, &vault);
    let file = |name: &str| format!("{owner}/{name}");
    let salt = std::fs::read(vault.join("SALT")).unwrap();
    let suite = |text| CryptoSuite::new(MasterKey::from_passphrase(text, Some(&salt)).unwrap());

    // Once as it came, and once with what opening it has made of it.
    for _ in 0..2 {
        let (mut engine, recovery) =
            Engine::open(&vault, PlatformDurability, EngineConfig::default()).unwrap();
        assert!(recovery.journal.truncation.is_none());
        if passphrase.is_some() {
            assert!(engine.unlock(None).is_err());
            assert!(engine.unlock(Some(suite("another passphrase"))).is_err());
        }
        engine.unlock(passphrase.map(suite)).unwrap();

        assert_eq!(read(&engine, &file("inline"), None), b"hello");
        assert_eq!(read(&engine, &file("blob"), None), bytes(1, 5000));
        assert_eq!(read(&engine, &file("overwritten"), Some(1)), bytes(2, 6000));
        assert_eq!(read(&engine, &file("overwritten"), None), bytes(3, 7000));
        assert_eq!(read(&engine, &file("packed"), None), bytes(5, 9000));
        assert_eq!(read(&engine, &file("packed2"), None), bytes(6, 9500));
        assert!(engine.head(&file("trash")).unwrap().is_none());
        assert!(engine.restore_with_lsn(&file("trash")).unwrap().is_some());
        assert_eq!(read(&engine, &file("trash"), None), bytes(4, 8000));
        assert!(engine.delete(&file("trash")).unwrap());

        engine
            .put(&file("new"), &b"written by this version"[..])
            .unwrap();
        let scrub = engine.scrub().unwrap();
        assert!(scrub.corrupt.is_empty() && scrub.missing.is_empty());
    }
}

#[test]
fn a_vault_from_v0_11_2_is_read_in_full() {
    read_everything(
        "v0.11.2",
        "plain",
        "users/usr_db3174632660c55d80edbed7",
        None,
    );
    read_everything(
        "v0.11.2",
        "encrypted",
        "users/usr_afa84f80f3eb0d0fcc1b89f2",
        Some("fixture passphrase"),
    );
}
