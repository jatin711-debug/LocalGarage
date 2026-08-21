//! Blob store tests.
//!
//! The property under test throughout: the store may be incomplete, but it is
//! never silently wrong.

use std::path::{Path, PathBuf};

use lg_core::blob::{BlobStore, Verification};
use lg_core::durability::PlatformDurability;
use lg_core::{Blake3, Error};

struct Fixture {
    _tmp: tempfile::TempDir,
    store: BlobStore<PlatformDurability>,
    blobs: PathBuf,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let blobs = tmp.path().join("blobs");
    let staging = tmp.path().join("staging");
    let store = BlobStore::open(&blobs, &staging, PlatformDurability).unwrap();
    Fixture {
        _tmp: tmp,
        store,
        blobs,
    }
}

/// Stage, seal, and link one buffer, reporting whether the blob was new.
fn put_tracked(
    store: &BlobStore<PlatformDurability>,
    session: &str,
    seq: u32,
    bytes: &[u8],
) -> (Blake3, bool) {
    let mut staged = store.stage(session, seq).unwrap();
    staged.write(bytes).unwrap();
    let sealed = store.seal(staged).unwrap();
    let hash = sealed.hash;
    let is_new = store.link(sealed).unwrap();
    (hash, is_new)
}

fn overwrite(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).expect("overwrite blob on disk");
}

#[test]
fn a_stored_blob_round_trips() {
    let f = fixture();
    let hash = f.store.put(b"hello storage").unwrap();

    assert!(f.store.contains(&hash));
    assert_eq!(f.store.get(&hash).unwrap(), b"hello storage");
    assert_eq!(hash, Blake3::of(b"hello storage"));
}

#[test]
fn blobs_are_filed_under_a_two_level_fanout() {
    let f = fixture();
    let hash = f.store.put(b"fanout").unwrap();

    let hex = hash.to_hex();
    let expected = f.blobs.join(&hex[0..2]).join(&hex[2..4]).join(&hex);
    assert_eq!(f.store.path_for(&hash), expected);
    assert!(
        expected.is_file(),
        "blob should live at the fanned-out path"
    );
}

#[test]
fn a_missing_blob_is_reported_as_missing() {
    let f = fixture();
    let absent = Blake3::of(b"never stored");

    assert!(!f.store.contains(&absent));
    assert!(matches!(
        f.store.get(&absent),
        Err(Error::BlobMissing { .. })
    ));
    assert_eq!(f.store.verify(&absent).unwrap(), Verification::Missing);
}

/// The single most important behaviour in this module: corrupt bytes are an
/// error, never a response.
#[test]
fn a_corrupt_blob_is_never_served() {
    let f = fixture();
    let hash = f.store.put(b"original content").unwrap();

    overwrite(&f.store.path_for(&hash), b"tampered content");

    match f.store.get(&hash) {
        Err(Error::BlobCorrupt {
            expected, actual, ..
        }) => {
            assert_eq!(expected, hash.to_hex());
            assert_ne!(actual, hash.to_hex());
        }
        other => panic!("expected BlobCorrupt, got {other:?}"),
    }
}

#[test]
fn verify_detects_corruption_without_returning_bytes() {
    let f = fixture();
    let hash = f.store.put(b"scrub me").unwrap();
    assert_eq!(f.store.verify(&hash).unwrap(), Verification::Ok { len: 8 });

    overwrite(&f.store.path_for(&hash), b"bad data");
    match f.store.verify(&hash).unwrap() {
        Verification::Corrupt {
            expected, actual, ..
        } => {
            assert_eq!(expected, hash);
            assert_ne!(actual, hash);
        }
        other => panic!("expected Corrupt, got {other:?}"),
    }
}

/// A sealed blob is durable but not yet part of the address space. Nothing may
/// be acknowledged on the strength of it until a commit record naming it lands.
#[test]
fn a_sealed_blob_is_not_reachable_until_it_is_linked() {
    let f = fixture();

    let mut staged = f.store.stage("session-a", 0).unwrap();
    staged.write(b"in flight").unwrap();
    let sealed = f.store.seal(staged).unwrap();

    assert_eq!(sealed.hash, Blake3::of(b"in flight"));
    assert!(
        !f.store.contains(&sealed.hash),
        "sealed is durable, but not yet addressable"
    );

    let hash = sealed.hash;
    assert!(f.store.link(sealed).unwrap());
    assert!(f.store.contains(&hash));
}

#[test]
fn linking_identical_content_twice_reports_the_second_as_not_new() {
    let f = fixture();

    let (first, first_new) = put_tracked(&f.store, "session-a", 0, b"duplicate");
    let (second, second_new) = put_tracked(&f.store, "session-b", 0, b"duplicate");

    assert_eq!(first, second);
    assert!(first_new);
    assert!(!second_new, "the second copy dedups away");
    assert_eq!(f.store.get(&first).unwrap(), b"duplicate");
}

/// A resident blob whose length disagrees with the copy we just verified cannot
/// be correct under its own name, so the good copy wins.
#[test]
fn a_resident_blob_of_the_wrong_length_is_replaced() {
    let f = fixture();
    let hash = f.store.put(b"the real content").unwrap();

    overwrite(&f.store.path_for(&hash), b"short");
    assert!(matches!(f.store.get(&hash), Err(Error::BlobCorrupt { .. })));

    let (again, is_new) = put_tracked(&f.store, "repair", 0, b"the real content");
    assert_eq!(again, hash);
    assert!(is_new, "the damaged resident copy was replaced");
    assert_eq!(f.store.get(&hash).unwrap(), b"the real content");
}

#[test]
fn a_same_length_corrupt_resident_is_replaced() {
    let f = fixture();
    let original = b"same length payload";
    let hash = f.store.put(original).unwrap();

    overwrite(&f.store.path_for(&hash), b"different content!!");
    assert_eq!(original.len(), b"different content!!".len());
    assert!(matches!(f.store.get(&hash), Err(Error::BlobCorrupt { .. })));

    let (again, is_new) = put_tracked(&f.store, "repair-same-length", 0, original);
    assert_eq!(again, hash);
    assert!(is_new, "same-length corruption must not deduplicate");
    assert_eq!(f.store.get(&hash).unwrap(), original);
}

#[test]
fn every_blob_is_enumerable_for_scrub_and_gc() {
    let f = fixture();
    let mut expected = vec![
        f.store.put(b"one").unwrap(),
        f.store.put(b"two").unwrap(),
        f.store.put(b"three").unwrap(),
    ];
    expected.sort();

    let mut seen = Vec::new();
    let count = f
        .store
        .for_each_blob(|hash, len| {
            seen.push((hash, len));
            Ok(())
        })
        .unwrap();

    assert_eq!(count, 3);
    seen.sort();
    let hashes: Vec<_> = seen.iter().map(|(h, _)| *h).collect();
    assert_eq!(hashes, expected);
    assert!(f.store.strays().unwrap().is_empty());
}

#[test]
fn files_that_are_not_blob_names_are_reported_as_strays() {
    let f = fixture();
    let hash = f.store.put(b"legit").unwrap();

    let stray = f
        .store
        .path_for(&hash)
        .parent()
        .unwrap()
        .join("not-a-blob.tmp");
    std::fs::write(&stray, b"junk").unwrap();

    assert_eq!(f.store.for_each_blob(|_, _| Ok(())).unwrap(), 1);
    assert_eq!(f.store.strays().unwrap(), vec![stray]);
}

#[test]
fn discarded_staging_leaves_nothing_behind() {
    let f = fixture();

    let mut staged = f.store.stage("doomed", 0).unwrap();
    staged.write(b"abandoned").unwrap();
    staged.discard().unwrap();

    assert!(!f.store.contains(&Blake3::of(b"abandoned")));
    assert_eq!(f.store.for_each_blob(|_, _| Ok(())).unwrap(), 0);
}

#[test]
fn session_staging_is_listed_and_droppable() {
    let f = fixture();

    let mut a = f.store.stage("session-a", 0).unwrap();
    a.write(b"partial upload").unwrap();
    let mut b = f.store.stage("session-b", 0).unwrap();
    b.write(b"another").unwrap();
    drop(a);
    drop(b);

    let mut sessions = f.store.staging_sessions().unwrap();
    sessions.sort();
    assert_eq!(sessions, vec!["session-a", "session-b"]);

    // The boot sweep drops staging that no session row claims.
    f.store.drop_session_staging("session-a").unwrap();
    assert_eq!(f.store.staging_sessions().unwrap(), vec!["session-b"]);

    // Dropping something already gone is not an error.
    f.store.drop_session_staging("session-a").unwrap();
}

#[test]
fn removing_a_blob_reports_whether_it_was_there() {
    let f = fixture();
    let hash = f.store.put(b"transient").unwrap();

    assert!(f.store.remove(&hash).unwrap());
    assert!(!f.store.contains(&hash));
    assert!(!f.store.remove(&hash).unwrap(), "second removal is a no-op");
}

#[test]
fn hashes_round_trip_through_hex_and_reject_uppercase() {
    let hash = Blake3::of(b"canonical");
    let hex = hash.to_hex();

    assert_eq!(hex.len(), 64);
    assert_eq!(Blake3::from_hex(&hex), Some(hash));

    // The data directory may be case-insensitive, so exactly one spelling is
    // allowed or two names could collide into one file.
    assert_eq!(Blake3::from_hex(&hex.to_uppercase()), None);
    assert_eq!(Blake3::from_hex("abc"), None);
    assert_eq!(Blake3::from_hex(&"z".repeat(64)), None);
}
