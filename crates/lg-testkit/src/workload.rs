//! The workload the crash harness kills.
//!
//! Deterministic, so a failure can be reproduced exactly, and shaped to cross
//! every boundary that matters: empty objects, objects either side of the inline
//! threshold, objects spanning several chunks, overwrites that create new
//! versions, deletes that release chunk references, and repeated content that
//! deduplicates onto chunks other objects already own.

use std::path::Path;
use std::time::Duration;

use lg_core::chunk::{ChunkEngine, FixedChunker};
use lg_core::durability::PlatformDurability;
use lg_core::engine::{Engine, EngineConfig, RetentionPolicy};
use lg_core::Result;

use crate::disk::Disk;
use crate::oracle::{AckLog, Op};

/// Small enough that a few kilobytes exercises multi-chunk objects.
pub const CHUNK_SIZE: usize = 8 * 1024;
pub const INLINE_MAX: usize = 512;

pub type HarnessEngine = Engine<Disk, FixedChunker>;

/// Shared by the victim and the verifier: they must agree, or reassembly would
/// differ from what was written for reasons that have nothing to do with crashes.
pub fn chunk_engine() -> ChunkEngine<FixedChunker> {
    ChunkEngine::new(FixedChunker::new(CHUNK_SIZE), INLINE_MAX)
}

pub fn config() -> EngineConfig {
    EngineConfig {
        // Floors off: the harness should not pass or fail based on how full the
        // developer disk happens to be.
        free_bytes_floor: 0,
        free_fraction_floor: 0.0,
        gc_grace: Duration::ZERO,
        ..EngineConfig::default()
    }
}

pub fn open(root: &Path) -> Result<HarnessEngine> {
    open_on(&Disk::Real, root)
}

pub fn open_on(disk: &Disk, root: &Path) -> Result<HarnessEngine> {
    Ok(Engine::open_with_chunker(root, disk.clone(), chunk_engine(), config())?.0)
}

pub fn object_name(i: u32) -> String {
    format!("objects/{i:05}")
}

/// Sizes chosen to sit exactly on the interesting boundaries.
pub fn content(i: u32) -> Vec<u8> {
    const SIZES: [usize; 10] = [
        0,
        7,
        INLINE_MAX - 1,
        INLINE_MAX,
        INLINE_MAX + 1,
        CHUNK_SIZE - 1,
        CHUNK_SIZE,
        CHUNK_SIZE + 1,
        CHUNK_SIZE * 2,
        CHUNK_SIZE * 2 + 37,
    ];
    let len = SIZES[i as usize % SIZES.len()];
    (0..len)
        .map(|b| (b as u32).wrapping_mul(2_654_435_761).wrapping_add(i) as u8)
        .collect()
}

/// A capture date for content `i`, in the order of `i % 20`, and the same
/// instant in Unix milliseconds.
pub fn photo_date(i: u32) -> (String, i64) {
    let second = i % 20;
    // A billion seconds after 1970 it was 01:46:40 on this day.
    let text = format!("2001-09-09T01:46:{}", 40 + second);
    (text, (1_000_000_000 + i64::from(second)) * 1000)
}

/// Store a capture date the way the daemon does after reading a photo.
fn date_photo(engine: &mut HarnessEngine, i: u32, data: &[u8]) -> Result<()> {
    engine.put_photo_dates(&[(lg_core::Blake3::of(data), Some(photo_date(i).0))])
}

/// Run the workload, bracketing every operation in the ack log.
///
/// Returns normally only if no failpoint fired. The interesting runs end with
/// the process gone.
pub fn run(disk: &Disk, root: &Path, ack_path: &Path, objects: u32) -> Result<()> {
    let mut engine = open_on(disk, root)?;
    let mut log = AckLog::create(ack_path).map_err(|e| lg_core::Error::io(ack_path, e))?;

    let io_err = |e| lg_core::Error::io(ack_path, e);

    for i in 0..objects {
        let name = object_name(i);
        let data = content(i);

        let op = Op::Put {
            name: name.clone(),
            size: data.len() as u64,
            hash: lg_core::Blake3::of(&data),
        };
        let id = log.begin(&op).map_err(io_err)?;
        engine.put(&name, &data[..])?;
        log.end(id).map_err(io_err)?;

        // Give every third a capture date, which moves it in date order.
        if i % 3 == 2 {
            date_photo(&mut engine, i, &data)?;
        }

        // Every fifth object, overwrite an earlier one: a second version sharing
        // an object identity, and chunk references released from under it.
        if i >= 5 && i % 5 == 4 {
            let target = object_name(i - 5);
            let data = content(i.wrapping_add(1_000));
            let op = Op::Put {
                name: target.clone(),
                size: data.len() as u64,
                hash: lg_core::Blake3::of(&data),
            };
            let id = log.begin(&op).map_err(io_err)?;
            engine.put(&target, &data[..])?;
            log.end(id).map_err(io_err)?;
        }

        // Every seventh, delete an earlier one, tombstoning its chunks.
        if i >= 7 && i % 7 == 6 {
            let target = object_name(i - 7);
            let op = Op::Delete {
                name: target.clone(),
            };
            let id = log.begin(&op).map_err(io_err)?;
            engine.delete(&target)?;
            log.end(id).map_err(io_err)?;
        }

        // Every eleventh, write content an earlier object already owns, so the
        // commit lands on chunks that may be mid-tombstone.
        if i >= 11 && i % 11 == 10 {
            let name = format!("dedup/{i:05}");
            let data = content(i - 11);
            let op = Op::Put {
                name: name.clone(),
                size: data.len() as u64,
                hash: lg_core::Blake3::of(&data),
            };
            let id = log.begin(&op).map_err(io_err)?;
            engine.put(&name, &data[..])?;
            log.end(id).map_err(io_err)?;
        }

        // Every 13th, run pack_small_blobs to exercise packed blob storage under crash victim execution
        if i % 13 == 12 {
            engine.pack_small_blobs(16 * 1024)?;
        }
    }

    Ok(())
}

/// Carry on after a process running [`run`] was killed: store the contents it
/// was busy with again, as a client would, under new names. They find chunks
/// whose writer never got to flush them. Packing comes first: it removes loose
/// copies of what a pack found on disk already holds.
pub fn run_after_kill(disk: &Disk, root: &Path, ack_path: &Path, objects: u32) -> Result<()> {
    let io = |e| lg_core::Error::io(ack_path, e);
    let last = AckLog::read(ack_path).map_err(io)?.pop();
    let mut log = AckLog::resume(ack_path).map_err(io)?;
    let mut engine = open_on(disk, root)?;
    engine.pack_small_blobs(16 * 1024)?;
    let busy_with = match last.map(|attempt| attempt.op) {
        Some(Op::Put { hash, .. }) => (0..objects)
            .chain(1_000..1_000 + objects)
            .map(content)
            .find(|data| lg_core::Blake3::of(data) == hash),
        _ => None,
    };
    for (i, data) in busy_with.into_iter().chain([content(3)]).enumerate() {
        let op = Op::Put {
            name: format!("again/{i}"),
            size: data.len() as u64,
            hash: lg_core::Blake3::of(&data),
        };
        let id = log.begin(&op).map_err(io)?;
        engine.put(op.name(), &data[..])?;
        log.end(id).map_err(io)?;
    }
    Ok(())
}

/// The hardening workload exercises name-scoped retries, capped Drop writes,
/// resumable commits and orphan collection with retained Trash and sessions.
/// Every acknowledged logical operation has an independent durable oracle.
pub fn run_hardening(disk: &Disk, root: &Path, ack_path: &Path, packed: bool) -> Result<()> {
    let mut engine = open_on(disk, root)?;
    let mut log = AckLog::create(ack_path).map_err(|e| lg_core::Error::io(ack_path, e))?;
    let io_err = |e| lg_core::Error::io(ack_path, e);

    for (name, seed) in [("users/alice/file", 6), ("users/bob/file", 7)] {
        let data = content(seed);
        let id = log
            .begin(&Op::Put {
                name: name.to_string(),
                size: data.len() as u64,
                hash: lg_core::Blake3::of(&data),
            })
            .map_err(io_err)?;
        engine.put_idempotent(name, "shared-key", &data[..])?;
        log.end(id).map_err(io_err)?;
    }

    let data = content(8);
    let id = log
        .begin(&Op::Put {
            name: "drop".to_string(),
            size: data.len() as u64,
            hash: lg_core::Blake3::of(&data),
        })
        .map_err(io_err)?;
    engine.put_with_quota_limit("drop", &data[..], "drop-cap", Some(data.len() as u64))?;
    log.end(id).map_err(io_err)?;
    if !matches!(
        engine.put_with_quota_limit(
            "over-cap",
            &content(9)[..],
            "drop-cap",
            Some(data.len() as u64)
        ),
        Err(lg_core::Error::ObjectTooLarge { .. })
    ) {
        return Err(lg_core::Error::Encode(
            "Drop cap failed before commit".to_string(),
        ));
    }

    let session = engine.create_upload_session("resumable")?;
    let data = content(9);
    engine.stage_upload_chunk_limited(&session, 0, &data[..], data.len() as u64)?;
    let id = log
        .begin(&Op::Put {
            name: "resumable".to_string(),
            size: data.len() as u64,
            hash: lg_core::Blake3::of(&data),
        })
        .map_err(io_err)?;
    engine.commit_upload_session(&session, Vec::new())?;
    log.end(id).map_err(io_err)?;

    let data = content(16);
    let id = log
        .begin(&Op::Put {
            name: "trash".to_string(),
            size: data.len() as u64,
            hash: lg_core::Blake3::of(&data),
        })
        .map_err(io_err)?;
    engine.put("trash", &data[..])?;
    log.end(id).map_err(io_err)?;
    let id = log
        .begin(&Op::Delete {
            name: "trash".to_string(),
        })
        .map_err(io_err)?;
    engine.delete("trash")?;
    log.end(id).map_err(io_err)?;

    let orphan = engine.create_upload_session("orphan")?;
    engine.stage_upload_chunk(&orphan, 0, &content(26)[..])?;
    engine.abort_upload_session(&orphan)?;
    let active = engine.create_upload_session("active")?;
    let active_data = content(27);
    engine.stage_upload_chunk(&active, 0, &active_data[..])?;
    if packed {
        engine.pack_small_blobs((CHUNK_SIZE * 3) as u64)?;
    }
    engine.collect_garbage(u64::MAX)?;

    let id = log
        .begin(&Op::Put {
            name: "active".to_string(),
            size: active_data.len() as u64,
            hash: lg_core::Blake3::of(&active_data),
        })
        .map_err(io_err)?;
    engine.commit_upload_session(&active, Vec::new())?;
    log.end(id).map_err(io_err)?;
    let id = log
        .begin(&Op::Put {
            name: "trash".to_string(),
            size: data.len() as u64,
            hash: lg_core::Blake3::of(&data),
        })
        .map_err(io_err)?;
    engine.restore_with_lsn("trash")?;
    log.end(id).map_err(io_err)?;
    Ok(())
}

/// Journal compaction under crash injection.
///
/// Spreads each object's history across a compacted and an uncompacted
/// segment, so copy-forward has to reorder it: overwrites whose older version
/// is copied past the newer one, deletes left behind their copied commits,
/// whole-object deletes followed by new versions, writes after a compaction,
/// and a restore of a version that has been copied forward. Every logical
/// operation is bracketed in the ack log; the verifier also rebuilds the index
/// from the compacted journal.
pub fn run_compaction(disk: &Disk, root: &Path, ack_path: &Path) -> Result<()> {
    fn put(
        engine: &mut HarnessEngine,
        log: &mut AckLog,
        ack_path: &Path,
        i: u32,
        seed: u32,
    ) -> Result<()> {
        let name = object_name(i);
        let data = content(seed);
        let id = log
            .begin(&Op::Put {
                name: name.clone(),
                size: data.len() as u64,
                hash: lg_core::Blake3::of(&data),
            })
            .map_err(|e| lg_core::Error::io(ack_path, e))?;
        engine.put(&name, &data[..])?;
        log.end(id).map_err(|e| lg_core::Error::io(ack_path, e))
    }

    fn delete(engine: &mut HarnessEngine, log: &mut AckLog, ack_path: &Path, i: u32) -> Result<()> {
        let name = object_name(i);
        let id = log
            .begin(&Op::Delete { name: name.clone() })
            .map_err(|e| lg_core::Error::io(ack_path, e))?;
        engine.delete(&name)?;
        log.end(id).map_err(|e| lg_core::Error::io(ack_path, e))
    }

    /// Bring back object `i`, last written with `seed`.
    fn restore(
        engine: &mut HarnessEngine,
        log: &mut AckLog,
        ack_path: &Path,
        i: u32,
        seed: u32,
    ) -> Result<()> {
        let data = content(seed);
        let id = log
            .begin(&Op::Put {
                name: object_name(i),
                size: data.len() as u64,
                hash: lg_core::Blake3::of(&data),
            })
            .map_err(|e| lg_core::Error::io(ack_path, e))?;
        engine.restore_with_lsn(&object_name(i))?;
        log.end(id).map_err(|e| lg_core::Error::io(ack_path, e))
    }

    let mut engine = open_on(disk, root)?;
    let mut log = AckLog::create(ack_path).map_err(|e| lg_core::Error::io(ack_path, e))?;
    let (e, l, a) = (&mut engine, &mut log, ack_path);

    // Segment A: first versions, plus history that is entirely old.
    for i in 0..8 {
        put(e, l, a, i, i)?;
    }
    put(e, l, a, 0, 100)?;
    delete(e, l, a, 1)?;
    e.roll_journal()?;

    // Segment B: later history for identities whose commits are in A.
    put(e, l, a, 1, 101)?; // new version after a whole-object delete
    put(e, l, a, 2, 102)?; // newer version than the one copied
    delete(e, l, a, 3)?; // delete left behind its copied commit
    delete(e, l, a, 6)?; // restored after it has been copied
    e.compact(0)?;

    // Writes after the first pass, then compact the copies themselves.
    put(e, l, a, 0, 200)?;
    put(e, l, a, 3, 103)?;
    e.roll_journal()?;
    delete(e, l, a, 4)?;
    e.compact(0)?;

    restore(e, l, a, 6, 6)?;
    put(e, l, a, 2, 202)?;
    e.roll_journal()?;
    e.compact(0)?;

    // The way the daemon does it: one segment, then others get a turn, and only
    // while there is enough to drop. Deleting and restoring is history that
    // leaves nothing behind.
    for i in 5..8 {
        for _ in 0..2 {
            delete(e, l, a, i)?;
            restore(e, l, a, i, i)?;
        }
        put(e, l, a, i + 3, i + 3)?;
        e.roll_journal()?;
    }
    for i in 0..4 {
        let stats = e.compact_with_policy(RetentionPolicy {
            min_dead_percent: 25,
            max_segments: 1,
            ..RetentionPolicy::default()
        })?;
        put(e, l, a, i, 300 + i)?;
        if stats.segments_compacted == 0 {
            break;
        }
    }
    Ok(())
}

/// Overwrite, make an older version current again, let old versions give way,
/// and let the rest expire, be collected and be compacted away. The versions
/// share chunks with each other, so a reference dropped once too often shows
/// as a damaged current file.
pub fn run_versions(disk: &Disk, root: &Path, ack_path: &Path) -> Result<()> {
    const NAMES: u32 = 3;
    /// 31 days: everything replaced until now is past its retention.
    const LATER_MS: u64 = 31 * 24 * 60 * 60 * 1000;

    /// Two chunks: one that every second version has too, and one of its own.
    fn body(name: u32, version: u32) -> Vec<u8> {
        let mut body = vec![(version % 2) as u8; CHUNK_SIZE];
        body.extend([name as u8, version as u8].repeat(CHUNK_SIZE / 4));
        body
    }
    let io = |e| lg_core::Error::io(ack_path, e);
    let mut engine = open_on(disk, root)?;
    let mut log = AckLog::create(ack_path).map_err(io)?;
    let mut change = |name: u32, data: &[u8], act: &mut dyn FnMut() -> Result<()>| {
        let id = log
            .begin(&Op::Put {
                name: object_name(name),
                size: data.len() as u64,
                hash: lg_core::Blake3::of(data),
            })
            .map_err(io)?;
        act()?;
        log.end(id).map_err(io)
    };

    for round in 0..3u32 {
        for name in 0..NAMES {
            for version in 1..=3u32 {
                let data = body(name, round * 3 + version);
                change(name, &data, &mut || {
                    engine.put(&object_name(name), &data[..]).map(drop)
                })?;
            }
        }
        // Each name has a previous version to go back to.
        let data = body(0, round * 3 + 2);
        let wanted = engine.reader().old_versions(&object_name(0), None, 1)?[0]
            .version
            .version;
        change(0, &data, &mut || {
            engine.restore_version(&object_name(0), wanted).map(drop)
        })?;
        // Trash and back, old versions included.
        let data = body(1, round * 3 + 3);
        let deleted = object_name(1);
        change(1, &data, &mut || {
            engine.delete(&deleted)?;
            engine.restore_with_lsn(&deleted).map(drop)
        })?;

        let old = engine.reader().old_version_usage("")?;
        engine.trim_old_versions("", old / 2)?;
        engine.roll_journal()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        if round > 0 {
            while engine.purge_expired_with_lsn(now + LATER_MS)?.is_some() {}
        }
        engine.collect_garbage(now + LATER_MS)?;
        engine.compact(0)?;
    }
    Ok(())
}

/// Commit in groups that share one journal sync, the way the daemon batches
/// concurrent requests.
///
/// No operation in a group is acknowledged until the group finishes, so a kill
/// anywhere inside one leaves the whole group in flight. Each group writes new
/// objects, writes one of them a second time (the second version must see the
/// first), and deletes an object an earlier group acknowledged.
pub fn run_group_commit(disk: &Disk, root: &Path, ack_path: &Path) -> Result<()> {
    fn account_object(i: u32) -> String {
        let account = if i.is_multiple_of(2) { "alice" } else { "bob" };
        format!("users/{account}/{}", object_name(i))
    }

    let mut engine = open_on(disk, root)?;
    let mut log = AckLog::create(ack_path).map_err(|e| lg_core::Error::io(ack_path, e))?;
    let io = |e| lg_core::Error::io(ack_path, e);

    for group in 0..10u32 {
        engine.begin_group()?;
        let mut in_flight = Vec::new();

        let mut put = |engine: &mut HarnessEngine, i: u32, seed: u32| -> Result<()> {
            let name = account_object(i);
            let data = content(seed);
            let id = log
                .begin(&Op::Put {
                    name: name.clone(),
                    size: data.len() as u64,
                    hash: lg_core::Blake3::of(&data),
                })
                .map_err(io)?;
            engine.put(&name, &data[..])?;
            in_flight.push(id);
            Ok(())
        };
        for j in 0..4u32 {
            put(&mut engine, group * 3 + j, group * 3 + j)?;
        }
        // Change the size as well as the bytes so charging both versions or
        // retaining the old size is visible in the recovered account usage.
        put(&mut engine, group * 3, group * 3 + 503)?;

        if group >= 2 {
            let name = account_object((group - 2) * 3 + 1);
            let id = log.begin(&Op::Delete { name: name.clone() }).map_err(io)?;
            engine.delete(&name)?;
            in_flight.push(id);
        }

        engine.finish_group()?;
        for id in in_flight {
            log.end(id).map_err(io)?;
        }
        date_photo(&mut engine, group, &content(group * 3 + 1))?;
    }
    Ok(())
}

/// Replicate records from primary to replica engine.
///
/// Log-ships chunks (via repair_blob) and journal records (via apply_replicated_record).
/// Exercises replication failpoints (`replication.*` and `blob.*repair*`) under crash injection.
pub fn run_replication(primary_root: &Path, replica_root: &Path) -> Result<u64> {
    let primary = open(primary_root)?;
    let mut replica = open(replica_root)?;

    let resume_lsn = replica.next_lsn();
    // A primary that never saw its last push acknowledged sends it again, and
    // a synchronous primary re-checks the follower's last record before
    // trusting its position. Recovery from any kill must accept that record
    // as identical, never as a divergence and never as a new append.
    if let Some(last) = resume_lsn.checked_sub(1) {
        if let Some(record) = primary.record_at(last)? {
            replica.apply_replicated_record(last, &record)?;
        }
    }
    let records = primary.read_records_from(resume_lsn, 1000)?;
    let mut replicated = 0;

    for (lsn, record) in records {
        if let lg_core::journal::Record::ObjectCommit(commit) = &record {
            if let lg_core::journal::Body::Chunked(chunks) = &commit.body {
                for chunk in chunks {
                    let mut data = Vec::new();
                    if let Some(_len) = primary.read_blob(&chunk.hash, &mut data)? {
                        replica.repair_blob(&chunk.hash, &data)?;
                    }
                }
            }
        }
        replica.apply_replicated_record(lsn, &record)?;
        replicated += 1;
    }

    Ok(replicated)
}

/// Create a verified backup after seeding one durable object. Used by the
/// crash harness to exercise backup publication failpoints in a real child.
pub fn run_backup(root: &Path, backup_root: &Path) -> Result<()> {
    let mut engine = open(root)?;
    let body = vec![77u8; 77_777];
    engine.put("backup/probe.bin", &body[..])?;
    lg_core::backup::create(&mut engine, backup_root, "snapshot")?;
    Ok(())
}

/// Edits written by [`run_configs`].
pub const CONFIG_EDITS: u32 = 24;
/// The two records each edit changes together.
pub const CONFIG_KEYS: [&str; 2] = ["people/a/1", "people/a/2"];

/// Two related config records rewritten together again and again, the way
/// naming people does, with compaction in between. After each edit returns,
/// its number is appended to `ack_path` and synced.
pub fn run_configs(disk: &Disk, root: &Path, ack_path: &Path) -> Result<()> {
    use std::io::Write;
    let io = |e| lg_core::Error::io(ack_path, e);
    let mut engine = open_on(disk, root)?;
    let mut acks = std::fs::File::create(ack_path).map_err(io)?;
    for edit in 1..=CONFIG_EDITS {
        engine.set_configs(&CONFIG_KEYS.map(|key| (key.to_string(), edit.to_string())))?;
        writeln!(acks, "{edit}").map_err(io)?;
        acks.sync_data().map_err(io)?;
        if edit % 8 == 0 {
            engine.roll_journal()?;
            engine.compact(0)?;
        }
    }
    Ok(())
}

/// The passphrases [`run_vault`] and its checks use.
pub const VAULT_PASSPHRASE: &str = "correct horse battery staple";
pub const WRONG_PASSPHRASE: &str = "correct horse battery stable";
/// Objects written by [`run_vault`].
pub const VAULT_OBJECTS: u32 = 6;

pub fn vault_key(passphrase: &str) -> Result<lg_core::crypto::CryptoSuite> {
    Ok(lg_core::crypto::CryptoSuite::new(
        lg_core::crypto::MasterKey::from_passphrase(passphrase, None)?,
    ))
}

/// The body [`run_vault`] stores under `vault/{n}`: inline and chunked.
pub fn vault_body(n: u32) -> Vec<u8> {
    vec![n as u8 + 1; [100, 30_000][n as usize % 2]]
}

/// Encrypt an empty vault and fill it. The number of each finished object is
/// appended to `ack_path` and synced.
pub fn run_vault(disk: &Disk, root: &Path, ack_path: &Path) -> Result<()> {
    use std::io::Write;
    let io = |e| lg_core::Error::io(ack_path, e);
    let mut acks = std::fs::File::create(ack_path).map_err(io)?;
    let mut engine = open_on(disk, root)?;
    engine.unlock(Some(vault_key(VAULT_PASSPHRASE)?))?;
    for n in 0..VAULT_OBJECTS {
        engine.put(&format!("vault/{n}"), &vault_body(n)[..])?;
        writeln!(acks, "{n}").map_err(io)?;
        acks.sync_data().map_err(io)?;
    }
    Ok(())
}

/// Salvage a store with a damaged journal, then collect everything a
/// collection is willing to.
pub fn run_salvage(root: &Path) -> Result<()> {
    let mut config = EngineConfig::default();
    config.journal.replay_policy = lg_core::journal::ReplayPolicy::SalvagePrefix;
    let (mut engine, _) = Engine::rebuild_index(root, PlatformDurability, config)?;
    match engine.collect_garbage(u64::MAX) {
        Ok(_) | Err(lg_core::Error::JournalSetAside { .. }) => Ok(()),
        Err(error) => Err(error),
    }
}
