use lg_core::crypto::{CryptoSuite, MasterKey};
use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_core::error::Error;
use tempfile::tempdir;

#[test]
fn encrypted_read_without_key_returns_key_required() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root).unwrap();

    let master_key = MasterKey::from_passphrase("top_secret_vault", None).unwrap();
    let (engine, _) = Engine::open(root, PlatformDurability, EngineConfig::default()).unwrap();
    let mut engine = engine.with_crypto(CryptoSuite::new(master_key.clone()));

    let secret_payload =
        b"Highly confidential payload that must never be exposed as raw ciphertext";
    engine.put("secret.txt", &secret_payload[..]).unwrap();
    drop(engine);

    // 1. Reopen engine WITHOUT encryption key
    let (engine_no_key, _) =
        Engine::open(root, PlatformDurability, EngineConfig::default()).unwrap();

    let mut out = Vec::new();
    let get_res = engine_no_key.get("secret.txt", &mut out);
    assert!(
        matches!(get_res, Err(Error::KeyRequired)),
        "Reading encrypted object without key must return Error::KeyRequired, got: {get_res:?}"
    );

    let mut range_out = Vec::new();
    let range_res = engine_no_key.get_range("secret.txt", 0, 10, &mut range_out);
    assert!(
        matches!(range_res, Err(Error::KeyRequired)),
        "Range read on encrypted object without key must return Error::KeyRequired, got: {range_res:?}"
    );
    drop(engine_no_key);

    // 2. Reopen engine with WRONG encryption key
    let wrong_key = MasterKey::from_passphrase("incorrect_passphrase", None).unwrap();
    let (engine_wrong_key, _) =
        Engine::open(root, PlatformDurability, EngineConfig::default()).unwrap();
    let engine_wrong_key = engine_wrong_key.with_crypto(CryptoSuite::new(wrong_key));

    let mut wrong_out = Vec::new();
    let wrong_res = engine_wrong_key.get("secret.txt", &mut wrong_out);
    assert!(
        matches!(wrong_res, Err(Error::WrongKey)),
        "Reading with wrong key must return Error::WrongKey, got: {wrong_res:?}"
    );
    drop(engine_wrong_key);

    // 3. Reopen engine with CORRECT key
    let (engine_correct, _) =
        Engine::open(root, PlatformDurability, EngineConfig::default()).unwrap();
    let engine_correct = engine_correct.with_crypto(CryptoSuite::new(master_key));

    let mut correct_out = Vec::new();
    let size = engine_correct
        .get("secret.txt", &mut correct_out)
        .unwrap()
        .unwrap();
    assert_eq!(size, secret_payload.len() as u64);
    assert_eq!(correct_out, secret_payload);
}

#[test]
fn plaintext_object_read_by_key_loaded_engine_returns_plaintext() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root).unwrap();

    // 1. Write plaintext object in unencrypted engine
    let (mut engine_plain, _) =
        Engine::open(root, PlatformDurability, EngineConfig::default()).unwrap();
    let plain_payload = b"Publicly readable documentation that does not need encryption";
    engine_plain.put("docs.txt", &plain_payload[..]).unwrap();
    drop(engine_plain);

    // 2. Reopen engine WITH a crypto suite loaded
    let master_key = MasterKey::from_passphrase("vault_key", None).unwrap();
    let (engine_with_key, _) =
        Engine::open(root, PlatformDurability, EngineConfig::default()).unwrap();
    let engine_with_key = engine_with_key.with_crypto(CryptoSuite::new(master_key));

    let mut out = Vec::new();
    let size = engine_with_key.get("docs.txt", &mut out).unwrap().unwrap();
    assert_eq!(size, plain_payload.len() as u64);
    assert_eq!(out, plain_payload);

    // Range read on plaintext object with key loaded computes exact offsets with 0 overhead
    let mut range_out = Vec::new();
    let range_size = engine_with_key
        .get_range("docs.txt", 0, 5, &mut range_out)
        .unwrap()
        .unwrap();
    assert_eq!(range_size, 6);
    assert_eq!(&range_out, b"Public");
}

fn suite(passphrase: &str) -> CryptoSuite {
    CryptoSuite::new(MasterKey::from_passphrase(passphrase, None).unwrap())
}

fn reopen(root: &std::path::Path) -> Engine<PlatformDurability, lg_core::chunk::FixedChunker> {
    Engine::open(root, PlatformDurability, EngineConfig::default())
        .unwrap()
        .0
}

/// A mistyped or forgotten passphrase used to be accepted: files written under
/// it could not be read with the right one, or were stored in the clear.
#[test]
fn an_encrypted_vault_refuses_a_wrong_or_missing_key() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root).unwrap();
    {
        let mut engine = reopen(root);
        engine.unlock(Some(suite("right"))).unwrap();
        engine.put("a", &b"secret"[..]).unwrap();
    }

    for rebuild in [false, true] {
        let mut engine = if rebuild {
            Engine::rebuild_index(root, PlatformDurability, EngineConfig::default())
                .unwrap()
                .0
        } else {
            reopen(root)
        };
        let next = engine.next_lsn();
        assert!(matches!(
            engine.unlock(Some(suite("wrong"))),
            Err(Error::VaultKeyMismatch)
        ));
        assert!(matches!(engine.unlock(None), Err(Error::VaultLocked)));
        assert!(matches!(
            engine.unlock_replica(Some(suite("wrong"))),
            Err(Error::VaultKeyMismatch)
        ));
        assert_eq!(engine.next_lsn(), next, "a refusal journals nothing");

        engine.unlock(Some(suite("right"))).unwrap();
        assert_eq!(engine.next_lsn(), next, "the check is recorded only once");
        let mut out = Vec::new();
        engine.get("a", &mut out).unwrap();
        assert_eq!(out, b"secret");
    }
}

/// Whatever attached the key, no write may leave the vault's own scheme: a
/// follower without the key that is promoted must not store plaintext.
#[test]
fn writes_are_refused_while_the_recorded_key_is_absent() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root).unwrap();
    let mut engine = reopen(root);
    engine.unlock(Some(suite("right"))).unwrap();
    engine.put("a", &b"secret"[..]).unwrap();

    engine.unlock_replica(None).unwrap();
    assert!(matches!(
        engine.put("b", &b"clear"[..]),
        Err(Error::VaultLocked)
    ));
    assert!(matches!(
        engine.create_upload_session("b"),
        Err(Error::VaultLocked)
    ));
    engine.set_crypto(Some(suite("wrong")));
    assert!(matches!(
        engine.put("b", &b"unreadable"[..]),
        Err(Error::VaultKeyMismatch)
    ));
    assert!(engine.head("b").unwrap().is_none());
}

/// Vaults encrypted before the check existed have no record. The key has to
/// decrypt something already stored before it is recorded, whether the
/// smallest object is inline or chunked.
#[test]
fn an_older_encrypted_vault_learns_its_key_from_a_stored_object() {
    for size in [10usize, 200_000] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        init(root).unwrap();
        {
            let mut engine = reopen(root).with_crypto(suite("right"));
            engine.put("old", &vec![7u8; size][..]).unwrap();
        }
        let mut engine = reopen(root);
        assert!(matches!(engine.unlock(None), Err(Error::VaultLocked)));
        assert!(matches!(
            engine.unlock(Some(suite("wrong"))),
            Err(Error::VaultKeyMismatch)
        ));
        engine.unlock(Some(suite("right"))).unwrap();
        drop(engine);

        // Recorded now: even with the object gone, another key is refused
        // while anything encrypted is kept.
        let mut engine = reopen(root);
        engine.delete("old").unwrap();
        assert!(matches!(
            engine.unlock(Some(suite("wrong"))),
            Err(Error::VaultKeyMismatch)
        ));
    }
}

/// An older vault may already hold files written under a mistyped passphrase.
/// It must still open with the right one.
#[test]
fn a_vault_that_already_mixes_keys_still_opens() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root).unwrap();
    {
        let mut engine = reopen(root).with_crypto(suite("typo"));
        engine.put("mistake", &b"x"[..]).unwrap();
        engine.set_crypto(Some(suite("right")));
        engine.put("good", &b"longer content"[..]).unwrap();
    }
    let mut engine = reopen(root);
    engine.unlock(Some(suite("right"))).unwrap();
    let mut out = Vec::new();
    engine.get("good", &mut out).unwrap();
    assert_eq!(out, b"longer content");
}

/// A typo in the first passphrase ever given must not lock an empty vault to
/// it, but an upload already in flight under it does.
#[test]
fn the_key_can_be_corrected_until_something_is_encrypted() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root).unwrap();
    let mut engine = reopen(root);
    engine
        .put("plain", &b"stored before encryption"[..])
        .unwrap();
    engine.unlock(Some(suite("typo"))).unwrap();
    engine.unlock(Some(suite("right"))).unwrap();
    assert!(matches!(engine.unlock(None), Err(Error::VaultLocked)));

    engine.unlock(Some(suite("right"))).unwrap();
    let session = engine.create_upload_session("big").unwrap();
    assert!(matches!(
        engine.unlock(Some(suite("typo"))),
        Err(Error::VaultKeyMismatch)
    ));
    engine.abandon_upload(&session);
    engine.unlock(Some(suite("typo"))).unwrap();
}
