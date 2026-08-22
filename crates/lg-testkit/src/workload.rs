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
use lg_core::engine::{Engine, EngineConfig};
use lg_core::Result;

use crate::oracle::{AckLog, Op};

/// Small enough that a few kilobytes exercises multi-chunk objects.
pub const CHUNK_SIZE: usize = 8 * 1024;
pub const INLINE_MAX: usize = 512;

pub type HarnessEngine = Engine<PlatformDurability, FixedChunker>;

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
    Ok(Engine::open_with_chunker(root, PlatformDurability, chunk_engine(), config())?.0)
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

/// Run the workload, bracketing every operation in the ack log.
///
/// Returns normally only if no failpoint fired. The interesting runs end with
/// the process gone.
pub fn run(root: &Path, ack_path: &Path, objects: u32) -> Result<()> {
    let mut engine = open(root)?;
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
        if i >= 13 && i % 13 == 12 {
            let _ = engine.pack_small_blobs(16 * 1024);
        }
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
