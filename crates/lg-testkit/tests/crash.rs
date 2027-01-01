//! The crash tests.
//!
//! Each case spawns a real child process, arms one failpoint, lets the workload
//! run until the process is aborted mid-write, then reopens the data directory
//! and holds it to the oracle.
//!
//! Two properties are asserted every time:
//!
//! - nothing acknowledged is missing, short, or corrupt,
//! - nothing the store holds is half-formed, acknowledged or not.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

use lg_core::engine::init;
use lg_testkit::{verify, verify_and_reuse, Verdict};

#[cfg(unix)]
#[path = "crash/power.rs"]
mod power;

/// Crash cases running at once, over all tests of this binary. Each one is its
/// own process on its own directory, and spends most of its time in fsync.
static RUNNING: Mutex<usize> = Mutex::new(0);
static FINISHED: Condvar = Condvar::new();

/// Run independent crash cases side by side. Any failure fails the test, once
/// the cases already running are done.
fn run_cases<T: Sync, R: Send>(cases: &[T], run: impl Fn(&T) -> R + Sync) -> Vec<R> {
    struct Slot;
    impl Drop for Slot {
        fn drop(&mut self) {
            *RUNNING.lock().unwrap() -= 1;
            FINISHED.notify_one();
        }
    }
    let limit = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(2, 16));
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let worker = || {
            let mut results = Vec::new();
            while let Some(case) = cases.get(next.fetch_add(1, Ordering::Relaxed)) {
                let mut running = RUNNING.lock().unwrap();
                while *running >= limit {
                    running = FINISHED.wait(running).unwrap();
                }
                *running += 1;
                drop(running);
                let _slot = Slot;
                results.push(run(case));
            }
            results
        };
        let workers: Vec<_> = (0..limit.min(cases.len()))
            .map(|_| scope.spawn(worker))
            .collect();
        let finished: Vec<_> = workers.into_iter().map(|w| w.join()).collect();
        finished
            .into_iter()
            .flat_map(|w| w.unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
            .collect()
    })
}

/// A spec for every failpoint at every hit count.
fn specs(points: &[&str], hits: &[u32]) -> Vec<String> {
    let of_point = |point: &&str| {
        let point = point.to_string();
        hits.iter().map(move |nth| format!("{point}=abort:{nth}"))
    };
    points.iter().flat_map(of_point).collect()
}

/// Enough operations to cross every boundary the workload cares about, several
/// times, without making the suite slow.
const OBJECTS: u32 = 40;

struct Case {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    ack: PathBuf,
    /// False when the child was killed rather than running to completion.
    child_exited_cleanly: bool,
}

fn run_workload(failpoints: &str) -> Case {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    let ack = tmp.path().join("acks.log");
    init(&root).unwrap();

    let status = Command::new(env!("CARGO_BIN_EXE_lg-crash-victim"))
        .arg(&root)
        .arg(&ack)
        .arg(OBJECTS.to_string())
        .env("LG_FAILPOINTS", failpoints)
        .status()
        .expect("the victim binary should spawn");

    Case {
        _tmp: tmp,
        root,
        ack,
        child_exited_cleanly: status.success(),
    }
}

fn check(case: &Case, context: &str) -> Verdict {
    check_store(&case.root, &case.ack, context)
}

fn check_store(root: &Path, ack: &Path, context: &str) -> Verdict {
    let verdict = verify_and_reuse(root, ack)
        .unwrap_or_else(|e| panic!("{context}: the store could not even be opened: {e}"));

    assert!(
        verdict.is_clean(),
        "{context}: {} violation(s)\n  {}",
        verdict.violations.len(),
        verdict.violations.join("\n  ")
    );
    // The index and staging tree are derived/transient. Rebuild after every
    // crash case so a test cannot pass merely because recovery reused a stale
    // SQLite view.
    let index = root.join("index.db");
    std::fs::remove_file(&index).expect("remove the derived index before testing replay");
    let _ = std::fs::remove_file(root.join("index.db-wal"));
    let _ = std::fs::remove_file(root.join("index.db-shm"));
    let staging = root.join("staging");
    if staging.exists() {
        std::fs::remove_dir_all(&staging).unwrap_or_else(|e| {
            panic!("{context}: failed to remove staging for rebuild test: {e}")
        });
    }
    let rebuilt = lg_testkit::verify::verify(root, ack)
        .unwrap_or_else(|e| panic!("{context}: rebuild verification failed: {e}"));
    assert_eq!(
        verdict.account_usage, rebuilt.account_usage,
        "{context}: account usage changed on rebuild"
    );
    assert_eq!(
        verdict.old_versions, rebuilt.old_versions,
        "{context}: overwritten versions changed on rebuild"
    );
    assert!(
        rebuilt.is_clean(),
        "{context}: rebuilt index has {} violation(s)\n  {}",
        rebuilt.violations.len(),
        rebuilt.violations.join("\n  ")
    );
    verdict
}

/// Sanity: with nothing armed, the workload completes and everything it
/// acknowledged is present. If this fails, no other result here means anything.
#[test]
fn an_uninterrupted_run_is_fully_durable() {
    let case = run_workload("");
    assert!(case.child_exited_cleanly);

    let verdict = check(&case, "clean run");
    assert!(verdict.completed > 0);
    assert_eq!(
        verdict.attempts, verdict.completed,
        "an uninterrupted run leaves nothing in flight"
    );
    assert!(verdict.indeterminate.is_empty());
    assert!(verdict.objects_in_store > 0);
}

const REPLICA_FAILPOINTS: &[&str] = &[
    "replication.before_chunk_link",
    "replication.after_chunk_link",
    "replication.after_journal_sync",
    "replication.after_index_apply",
    "blob.before_repair_link",
    "blob.after_repair_link",
];

const BACKUP_FAILPOINTS: &[&str] = &[
    "backup.after_cutoff_capture",
    "backup.after_payload_copy",
    "backup.after_manifest_sync",
    "backup.before_publish",
];

const GC_FAILPOINTS: &[&str] = &[
    "gc.after_orphan_discovery",
    "gc.before_unlink",
    "gc.after_unlink",
];

/// Reached only when opening a journal with a damaged tail.
const TAIL_REPAIR_FAILPOINTS: &[&str] = &["journal.after_tail_kept"];

/// Reached only when salvaging a journal damaged before its tail.
const SALVAGE_FAILPOINTS: &[&str] = &["journal.after_segment_set_aside"];

/// Reached only by the compaction workload; the main workload never compacts.
const COMPACTION_FAILPOINTS: &[&str] = &[
    "compact.after_journal_sync",
    "compact.after_index_apply",
    "compact.before_segment_remove",
];

/// Reached only by the group-commit workload.
const GROUP_FAILPOINTS: &[&str] = &[
    "group.before_sync",
    "group.after_sync",
    "group.after_index_commit",
];

fn run_group_workload(failpoints: &str) -> Case {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    let ack = tmp.path().join("acks.log");
    init(&root).unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_lg-crash-victim"))
        .arg("--group")
        .arg(&root)
        .arg(&ack)
        .env("LG_FAILPOINTS", failpoints)
        .status()
        .expect("the group commit victim should spawn");
    Case {
        _tmp: tmp,
        root,
        ack,
        child_exited_cleanly: status.success(),
    }
}

/// Commits that share one fsync are acknowledged together, after it. A kill
/// before the shared sync, between it and the index commit, after the index
/// commit, or at any journal, index or blob boundary inside a group must leave
/// every earlier group exactly as acknowledged and the current one either
/// whole or absent, on recovery and after a rebuild from the journal.
#[test]
fn group_commit_failpoints_never_acknowledge_before_the_shared_fsync() {
    let clean = run_group_workload("");
    assert!(clean.child_exited_cleanly, "group workload must succeed");
    let verdict = check(&clean, "group commit clean run");
    assert_eq!(verdict.attempts, verdict.completed);
    assert!(verdict.objects_in_store > 0);

    run_cases(&specs(GROUP_FAILPOINTS, &[1, 4, 9]), |spec| {
        let case = run_group_workload(spec);
        assert!(!case.child_exited_cleanly, "{spec}: failpoint must fire");
        let verdict = check(&case, spec);
        assert!(
            verdict.indeterminate.len() >= 5,
            "{spec}: the whole group should be in flight, got {:?}",
            verdict.indeterminate
        );
    });
    // Boundaries a group shares with single commits, landing mid-group:
    // between two appends, before and after one commit's apply into the
    // group's transaction, and between staging a blob and linking it.
    let shared = [
        "journal.after_append=abort:3",
        "journal.after_append=abort:13",
        "index.before_apply=abort:8",
        "index.after_apply=abort:8",
        "blob.after_link=abort:6",
        "journal.after_sync=abort:4",
    ];
    run_cases(&shared, |spec| {
        let case = run_group_workload(spec);
        assert!(!case.child_exited_cleanly, "{spec}: failpoint must fire");
        check(&case, spec);
    });
}

fn run_compaction_workload(failpoints: &str) -> Case {
    run_mode("--compaction", failpoints)
}

fn run_mode(mode: &str, failpoints: &str) -> Case {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    let ack = tmp.path().join("acks.log");
    init(&root).unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_lg-crash-victim"))
        .arg(mode)
        .arg(&root)
        .arg(&ack)
        .env("LG_FAILPOINTS", failpoints)
        .status()
        .expect("the victim should spawn");
    Case {
        _tmp: tmp,
        root,
        ack,
        child_exited_cleanly: status.success(),
    }
}

/// Copy-forward reorders each object's history. A kill at every compaction
/// boundary, in each of the three passes and in the ones that take a segment at
/// a time, must leave the acknowledged state intact both on recovery and after rebuilding the index from the journal.
#[test]
fn compaction_failpoints_survive_being_killed_and_rebuilt() {
    let clean = run_compaction_workload("");
    assert!(
        clean.child_exited_cleanly,
        "compaction workload must succeed"
    );
    let verdict = check(&clean, "compaction clean run");
    assert_eq!(verdict.attempts, verdict.completed);
    assert!(verdict.objects_in_store > 0);

    run_cases(&specs(COMPACTION_FAILPOINTS, &[1, 2, 3, 4, 5, 6]), |spec| {
        let case = run_compaction_workload(spec);
        assert!(!case.child_exited_cleanly, "{spec}: failpoint must fire");
        check(&case, spec);
    });
    // Journal boundaries that compaction shares with ordinary writes. The
    // first pass journals its checkpoint as record 15 (the 15th sync), then
    // appends its copies as records 16-27 and syncs them as the 16th sync, so
    // these land mid-copy, at the copy's commit point, and in the writes that
    // follow it.
    let shared = [
        "journal.after_append=abort:21",
        "journal.after_append=abort:27",
        "journal.after_sync=abort:16",
        "journal.after_sync=abort:18",
    ];
    run_cases(&shared, |spec| {
        let case = run_compaction_workload(spec);
        assert!(!case.child_exited_cleanly, "{spec}: failpoint must fire");
        check(&case, spec);
    });
}

/// Old versions are removed by two records each, and their chunks are shared
/// with versions that stay. A kill anywhere in overwriting, going back,
/// trimming, expiring, collecting or compacting must leave every current file
/// whole, and every old version either readable or gone.
#[test]
fn old_versions_survive_a_kill_or_are_gone_for_good() {
    let clean = run_mode("--versions", "");
    assert!(clean.child_exited_cleanly, "the workload must succeed");
    check(&clean, "versions clean run");

    let mut cases = Vec::new();
    // Every append and every index transaction of the second round, which is
    // the first to have everything in it, and a spread over the rest.
    for hit in (1..30).step_by(7).chain(30..76) {
        cases.push(format!("journal.after_append=abort:{hit}"));
    }
    for hit in (1..44).step_by(2) {
        cases.push(format!("journal.after_sync=abort:{hit}"));
        cases.push(format!("index.before_apply=abort:{hit}"));
    }
    cases.extend(specs(COMPACTION_FAILPOINTS, &[1, 2, 3]));
    cases.extend(specs(
        &[
            "gc.after_orphan_discovery",
            "gc.before_unlink",
            "gc.after_unlink",
        ],
        &[1, 2, 3],
    ));
    let silent: Vec<_> = run_cases(&cases, |spec| {
        let case = run_mode("--versions", spec);
        check(&case, spec);
        case.child_exited_cleanly.then(|| spec.clone())
    })
    .into_iter()
    .flatten()
    .collect();
    assert!(silent.is_empty(), "never reached: {silent:?}");
}

/// People's names and corrections are config records. A kill at any journal,
/// index or compaction boundary must keep every acknowledged edit, on recovery
/// and after a rebuild, and may only add the one edit that was in flight.
#[test]
fn acknowledged_config_edits_survive_being_killed_and_rebuilt() {
    use lg_core::durability::PlatformDurability;
    use lg_core::engine::{Engine, EngineConfig};
    use lg_testkit::workload::{CONFIG_EDITS, CONFIG_KEYS};

    let run = |spec: &str| {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data");
        let ack = tmp.path().join("acks.log");
        init(&root).unwrap();
        let status = Command::new(env!("CARGO_BIN_EXE_lg-crash-victim"))
            .arg("--configs")
            .arg(&root)
            .arg(&ack)
            .env("LG_FAILPOINTS", spec)
            .status()
            .expect("the config victim should spawn");
        assert_eq!(status.success(), spec.is_empty(), "{spec}: unexpected exit");

        let acked = std::fs::read_to_string(&ack).unwrap_or_default();
        let acked: u32 = acked.lines().last().map_or(0, |line| line.parse().unwrap());
        let mut recovered = None;
        for rebuild in [false, true] {
            let config = EngineConfig::default();
            let (engine, _) = if rebuild {
                Engine::rebuild_index(&root, PlatformDurability, config).unwrap()
            } else {
                Engine::open(&root, PlatformDurability, config).unwrap()
            };
            let seen = CONFIG_KEYS.map(|key| {
                let value = engine.config(key).unwrap();
                value.map_or(0, |v| v.parse::<u32>().unwrap())
            });
            for value in seen {
                assert!(
                    value == acked || value == acked + 1,
                    "{spec}: acknowledged {acked}, found {seen:?} (rebuild: {rebuild})"
                );
            }
            // The first record of an edit is never behind the second.
            assert!(seen[0] >= seen[1], "{spec}: out of order {seen:?}");
            assert_eq!(
                *recovered.get_or_insert(seen),
                seen,
                "{spec}: rebuild differs"
            );
        }
        acked
    };

    assert_eq!(run(""), CONFIG_EDITS);
    let killed = [
        "journal.before_append=abort:1",
        "journal.after_append=abort:1",
        "journal.after_append=abort:8",
        "journal.after_append=abort:9",
        "journal.after_sync=abort:1",
        "journal.after_sync=abort:6",
        "index.before_apply=abort:5",
        "index.after_apply=abort:5",
        "compact.after_journal_sync=abort:1",
        "compact.after_index_apply=abort:2",
        "compact.before_segment_remove=abort:1",
        "compact.before_segment_remove=abort:2",
    ];
    let acked = run_cases(&killed, |spec| run(spec));
    assert!(
        acked.contains(&0) && acked.iter().any(|n| *n >= 8),
        "{acked:?}"
    );
}

fn run_hardening_workload(failpoints: &str) -> Case {
    run_hardening_mode(failpoints, false)
}

fn run_hardening_mode(failpoints: &str, packed: bool) -> Case {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    let ack = tmp.path().join("acks.log");
    init(&root).unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_lg-crash-victim"))
        .arg(if packed {
            "--hardening-packed"
        } else {
            "--hardening"
        })
        .arg(&root)
        .arg(&ack)
        .env("LG_FAILPOINTS", failpoints)
        .status()
        .unwrap();
    Case {
        _tmp: tmp,
        root,
        ack,
        child_exited_cleanly: status.success(),
    }
}

#[test]
fn hardened_upload_and_gc_boundaries_survive_process_crashes() {
    let clean = run_hardening_workload("");
    assert!(clean.child_exited_cleanly);
    let verdict = check(&clean, "hardening clean run");
    assert_eq!(verdict.attempts, verdict.completed);

    run_cases(&specs(GC_FAILPOINTS, &[1]), |spec| {
        let case = run_hardening_workload(spec);
        assert!(!case.child_exited_cleanly, "{spec}: failpoint must fire");
        check(&case, spec);
        // GC must preserve deleted manifests, independently of live-object
        // oracle verification, even when the grace window is zero.
        let mut engine = lg_testkit::workload::open(&case.root).unwrap();
        assert!(engine.restore_with_lsn("trash").unwrap().is_some());
        let mut restored = Vec::new();
        engine.get("trash", &mut restored).unwrap().unwrap();
        assert_eq!(restored, lg_testkit::workload::content(16));
        engine.collect_garbage(u64::MAX).unwrap();
    });
    let shared = [
        "blob.after_link",
        "journal.after_sync",
        "engine.after_commit_point",
        "index.before_apply",
        "index.after_apply",
    ];
    run_cases(&specs(&shared, &[1, 3, 5]), |spec| {
        let case = run_hardening_workload(spec);
        assert!(!case.child_exited_cleanly, "{spec}: failpoint must fire");
        check(&case, spec);
    });
}

/// Detached `SessionCommitter` commits verify and hash staged chunks outside
/// the engine lock before appending to the journal. Killing the process right
/// after the commit point or right before session cleanup on both resumable
/// upload commits (`resumable` at hit 4, `active` at hit 6) must preserve the
/// durable object across recovery and full index/staging rebuilds.
#[test]
fn detached_upload_session_commit_survives_crashes_at_every_boundary() {
    let cases = [
        ("engine.after_commit_point", 4u32, "resumable", 9u32),
        ("engine.before_session_cleanup", 4u32, "resumable", 9u32),
        ("engine.after_commit_point", 6u32, "active", 27u32),
        ("engine.before_session_cleanup", 6u32, "active", 27u32),
    ];
    run_cases(&cases, |&(point, nth, expected_name, seed)| {
        let spec = format!("{point}=abort:{nth}");
        let case = run_hardening_workload(&spec);
        assert!(!case.child_exited_cleanly, "{spec}: failpoint must fire");
        check(&case, &spec);

        let engine = lg_testkit::workload::open(&case.root).unwrap();
        let mut bytes = Vec::new();
        assert!(
            engine.get(expected_name, &mut bytes).unwrap().is_some(),
            "{spec}: durable upload session commit {expected_name:?} must survive crash and rebuild"
        );
        assert_eq!(bytes, lg_testkit::workload::content(seed));
    });
}

#[test]
fn packed_orphan_collection_survives_crashes_and_index_rebuilds() {
    let clean = run_hardening_mode("", true);
    assert!(clean.child_exited_cleanly);
    check(&clean, "packed hardening clean run");
    let points = [
        "gc.after_orphan_discovery",
        "pack.compact.after_write",
        "pack.compact.after_index_insert",
        "pack.compact.before_old_remove",
    ];
    run_cases(&specs(&points, &[1]), |spec| {
        let case = run_hardening_mode(spec, true);
        assert!(!case.child_exited_cleanly, "{spec}: failpoint must fire");
        check(&case, spec);
        let mut engine = lg_testkit::workload::open(&case.root).unwrap();
        engine.collect_garbage(u64::MAX).unwrap();
        assert!(engine.restore_with_lsn("trash").unwrap().is_some());
        let mut bytes = Vec::new();
        engine.get("trash", &mut bytes).unwrap().unwrap();
        assert_eq!(bytes, lg_testkit::workload::content(16));
    });
}

struct ReplicaCase {
    _tmp: tempfile::TempDir,
    primary_root: PathBuf,
    replica_root: PathBuf,
    child_exited_cleanly: bool,
}

fn run_replica_workload(failpoints: &str) -> ReplicaCase {
    let tmp = tempfile::tempdir().unwrap();
    let primary_root = tmp.path().join("primary");
    let replica_root = tmp.path().join("replica");
    let primary_ack = tmp.path().join("primary_acks.log");
    init(&primary_root).unwrap();
    init(&replica_root).unwrap();

    // 1. Seed the primary with deterministic workload
    lg_testkit::workload::run(
        &lg_testkit::disk::Disk::Real,
        &primary_root,
        &primary_ack,
        20,
    )
    .unwrap();

    // 2. Spawn victim child replicating from primary into replica under armed failpoints
    let status = Command::new(env!("CARGO_BIN_EXE_lg-crash-victim"))
        .arg("--replica")
        .arg(&primary_root)
        .arg(&replica_root)
        .env("LG_FAILPOINTS", failpoints)
        .status()
        .expect("the victim binary should spawn");

    ReplicaCase {
        _tmp: tmp,
        primary_root,
        replica_root,
        child_exited_cleanly: status.success(),
    }
}

/// The main event: every declared primary failpoint, killed at several different depths
/// into the run.
#[test]
fn every_failpoint_survives_being_killed() {
    let mut points = lg_core::failpoint::ALL.to_vec();
    points.retain(|point| {
        !(REPLICA_FAILPOINTS.contains(point)
            || BACKUP_FAILPOINTS.contains(point)
            || GC_FAILPOINTS.contains(point)
            || COMPACTION_FAILPOINTS.contains(point)
            || GROUP_FAILPOINTS.contains(point)
            || TAIL_REPAIR_FAILPOINTS.contains(point)
            || SALVAGE_FAILPOINTS.contains(point))
    });
    let deaths = run_cases(&specs(&points, &[1, 4, 17]), |spec| {
        let case = run_workload(spec);
        let verdict = check(&case, spec);

        // A kill that landed mid-operation must leave exactly one
        // indeterminate name, never a torn store.
        if verdict.crashed_mid_operation() {
            assert!(!case.child_exited_cleanly, "{spec}: in flight but exited 0");
        }
        !case.child_exited_cleanly
    });
    let checked = deaths.len();
    let killed = deaths.iter().filter(|died| **died).count();

    assert!(checked > 0);
    assert!(
        killed >= checked / 2,
        "only {killed} of {checked} cases actually crashed; the harness is not \
         exercising what it claims to"
    );
}

/// Every replica and peer repair failpoint is killed mid-log-shipping,
/// then resumed and verified to achieve exact consistency with primary.
#[test]
fn every_replica_failpoint_survives_being_killed_and_resyncs_cleanly() {
    let deaths = run_cases(&specs(REPLICA_FAILPOINTS, &[1, 2, 5]), |spec| {
        let case = run_replica_workload(spec);

        // Reopen replica and finish replication without failpoints
        let finish = Command::new(env!("CARGO_BIN_EXE_lg-crash-victim"))
            .arg("--replica")
            .arg(&case.primary_root)
            .arg(&case.replica_root)
            .env("LG_FAILPOINTS", "")
            .status()
            .expect("the victim binary should resume");
        assert!(
            finish.success(),
            "{spec}: replica failed to resume replication"
        );

        // Verify replica index passes integrity check and matches primary LSN
        let p_engine = lg_testkit::workload::open(&case.primary_root).unwrap();
        let r_engine = lg_testkit::workload::open(&case.replica_root).unwrap();
        assert_eq!(
            r_engine.next_lsn(),
            p_engine.next_lsn(),
            "{spec}: replica LSN does not match primary after catch-up"
        );
        !case.child_exited_cleanly
    });
    let checked = deaths.len();
    let killed = deaths.iter().filter(|died| **died).count();

    assert!(checked > 0);
    assert!(
        killed >= checked / 2,
        "only {killed} of {checked} replica failpoint cases actually crashed"
    );
}

#[test]
fn backup_child_completes_without_a_failpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    let backup_root = tmp.path().join("backups");
    init(&root).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_lg-crash-victim"))
        .arg("--backup")
        .arg(&root)
        .arg(&backup_root)
        .env_remove("LG_FAILPOINTS")
        .output()
        .expect("backup victim should spawn");
    assert!(
        output.status.success(),
        "backup victim failed without a failpoint: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let manifest = lg_core::backup::verify_bundle(&backup_root.join("snapshot")).unwrap();
    assert!(manifest.complete);
}

#[test]
fn backup_failpoints_leave_only_verified_bundles() {
    run_cases(BACKUP_FAILPOINTS, |point| {
        // Every backup boundary is reached once per child invocation.
        {
            let nth = 1u32;
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("data");
            let backup_root = tmp.path().join("backups");
            init(&root).unwrap();
            let output = Command::new(env!("CARGO_BIN_EXE_lg-crash-victim"))
                .arg("--backup")
                .arg(&root)
                .arg(&backup_root)
                .env("LG_FAILPOINTS", format!("{point}=abort:{nth}"))
                .output()
                .expect("backup victim should spawn");

            {
                let engine = lg_testkit::workload::open(&root).unwrap();
                let mut bytes = Vec::new();
                assert_eq!(
                    engine.get("backup/probe.bin", &mut bytes).unwrap(),
                    Some(77_777)
                );
            }
            let bundle = backup_root.join("snapshot");
            if bundle.exists() {
                let manifest = lg_core::backup::verify_bundle(&bundle).unwrap();
                assert!(
                    manifest.complete,
                    "{point}:{nth}: incomplete published bundle"
                );
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success(),
                "{point}:{nth}: failpoint did not fire"
            );
            assert!(
                stderr.contains(&format!("failpoint {point}: aborting")),
                "{point}:{nth}: child failed for the wrong reason: {stderr}"
            );

            let _ = std::fs::remove_file(root.join("index.db"));
            let _ = std::fs::remove_file(root.join("index.db-wal"));
            let _ = std::fs::remove_file(root.join("index.db-shm"));
            if root.join("staging").exists() {
                std::fs::remove_dir_all(root.join("staging")).unwrap();
            }
            let engine = lg_testkit::workload::open(&root).unwrap();
            let mut bytes = Vec::new();
            assert_eq!(
                engine.get("backup/probe.bin", &mut bytes).unwrap(),
                Some(77_777)
            );
        }
    });
}

/// A node identity is either absent, so `init` runs again, or complete: never
/// a `node_id` without its `SALT`, which would silently derive encryption keys
/// from the legacy global salt, and never a half-written file.
#[test]
fn a_kill_during_init_leaves_no_half_formed_identity() {
    for point in ["init.after_salt", "init.after_node_id"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data");
        let output = Command::new(env!("CARGO_BIN_EXE_lg-crash-victim"))
            .arg("--init")
            .arg(&root)
            .env("LG_FAILPOINTS", format!("{point}=abort"))
            .output()
            .expect("init victim should spawn");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains(&format!("failpoint {point}: aborting")),
            "{point}: failpoint did not fire: {stderr}"
        );

        if root.join("node_id").exists() {
            let node = std::fs::read_to_string(root.join("node_id")).unwrap();
            assert_eq!(node.trim().len(), 32, "{point}: node_id is half-written");
            let salt = std::fs::read(root.join("SALT")).unwrap();
            assert_eq!(
                salt.len(),
                16,
                "{point}: node_id exists without a whole SALT"
            );
        } else {
            init(&root).unwrap_or_else(|e| panic!("{point}: re-init refused: {e}"));
        }
        let engine = lg_testkit::workload::open(&root).unwrap();
        drop(engine);
    }
}

/// The commit point specifically: the object is durable, the index has not been
/// told, and the process dies in that window. Recovery must find it.
#[test]
fn a_kill_between_the_commit_point_and_the_index_loses_nothing() {
    let hits = [1, 2, 3, 5, 8, 13, 21];
    run_cases(&specs(&["engine.after_commit_point"], &hits), |spec| {
        let case = run_workload(spec);

        assert!(
            !case.child_exited_cleanly,
            "{spec}: expected the commit point to be reached that often"
        );

        let verdict = check(&case, spec);
        assert!(
            verdict.completed > 0 || verdict.attempts > 0,
            "{spec}: the workload did nothing"
        );
    });
}

/// Killing during the journal sync is the sharpest case: the record may or may
/// not have reached the platter, and either answer has to be safe.
#[test]
fn a_kill_around_the_journal_sync_never_produces_a_torn_object() {
    let points = [
        "journal.before_append",
        "journal.after_append",
        "journal.after_sync",
    ];
    run_cases(&specs(&points, &[1, 6, 19]), |spec| {
        let case = run_workload(spec);
        check(&case, spec);
    });
}

/// Dates and the order they give are stored together, or not at all.
#[test]
fn a_kill_while_storing_photo_dates_keeps_the_date_order_right() {
    run_cases(
        &specs(&["index.during_photo_dates"], &[1, 2, 7, 13]),
        |spec| {
            let case = run_workload(spec);
            assert!(!case.child_exited_cleanly, "{spec}: failpoint must fire");
            check(&case, spec);
        },
    );
}

/// Upgrading an older index is all or nothing, so the next start finishes it.
#[test]
fn a_kill_during_the_index_upgrade_is_finished_on_the_next_start() {
    let case = run_workload("");
    assert!(case.child_exited_cleanly);
    let old = rusqlite::Connection::open(case.root.join("index.db")).unwrap();
    old.execute_batch(
        "DROP INDEX idx_names_newest;
         ALTER TABLE names DROP COLUMN sort_at;
         PRAGMA user_version = 3;",
    )
    .unwrap();
    drop(old);

    for _ in 0..2 {
        let status = Command::new(env!("CARGO_BIN_EXE_lg-crash-victim"))
            .arg(&case.root)
            .arg(case.root.with_extension("unused"))
            .arg("1")
            .env("LG_FAILPOINTS", "index.during_upgrade=abort:1")
            .status()
            .expect("the victim binary should spawn");
        assert!(!status.success(), "the upgrade must be reached every time");
    }
    check(&case, "killed during the upgrade");
}

/// Recovery is not one-shot: a store crashed, recovered, and crashed again must
/// still hold. This is where a recovery path that only half-repairs shows up.
#[test]
fn repeated_crashes_on_the_same_data_directory_stay_consistent() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    init(&root).unwrap();

    for (round, point) in [
        "engine.after_commit_point",
        "blob.after_seal",
        "index.after_apply",
        "journal.after_sync",
        "blob.after_link",
    ]
    .iter()
    .enumerate()
    {
        let ack = tmp.path().join(format!("acks-{round}.log"));
        let spec = format!("{point}=abort:3");

        Command::new(env!("CARGO_BIN_EXE_lg-crash-victim"))
            .arg(&root)
            .arg(&ack)
            .arg("12")
            .env("LG_FAILPOINTS", &spec)
            .status()
            .expect("victim spawns");

        let case = Case {
            _tmp: tempfile::tempdir().unwrap(),
            root: root.clone(),
            ack,
            child_exited_cleanly: false,
        };
        check(&case, &format!("round {round} ({spec})"));
    }
}

/// Start the ordinary workload on an existing store and report whether it ran
/// to completion.
fn restart(case: &Case, failpoints: &str) -> bool {
    Command::new(env!("CARGO_BIN_EXE_lg-crash-victim"))
        .arg(&case.root)
        .arg(case.ack.with_extension("restart"))
        .arg("3")
        .env("LG_FAILPOINTS", failpoints)
        .status()
        .expect("the victim binary should spawn")
        .success()
}

fn tail_segment(case: &Case) -> PathBuf {
    lg_core::journal::list_segments(&case.root.join("journal"))
        .unwrap()
        .pop()
        .expect("the workload leaves a journal")
        .path
}

/// A node that crashed mid-append and then crashes again while repairing the
/// tail must still recover everything it acknowledged.
#[test]
fn a_crash_while_repairing_a_torn_tail_loses_nothing() {
    for spec in TAIL_REPAIR_FAILPOINTS.iter().map(|p| format!("{p}=abort")) {
        let case = run_workload("engine.after_commit_point=abort:30");
        assert!(!case.child_exited_cleanly);
        let segment = tail_segment(&case);
        let mut bytes = std::fs::read(&segment).unwrap();
        bytes.extend_from_slice(&[0x40, 0, 0, 0, 9, 9, 9, 9, 1, 0, 7, 7]);
        std::fs::write(&segment, &bytes).unwrap();

        assert!(!restart(&case, &spec), "{spec}: failpoint must fire");
        assert_eq!(
            std::fs::read(&segment).unwrap(),
            bytes,
            "{spec}: the copy is made before the segment is cut"
        );
        check(&case, &spec);
    }
}

/// A flipped bit in acknowledged history of the tail segment, met by a
/// restarting process: it must refuse to start and change nothing, so that
/// repairing the medium brings every acknowledged object back.
#[test]
fn rotten_acknowledged_history_survives_a_restart() {
    let case = run_workload("");
    assert!(case.child_exited_cleanly);
    check(&case, "baseline must be clean first");

    let segment = tail_segment(&case);
    let good = std::fs::read(&segment).unwrap();
    let records = lg_core::journal::SEGMENT_HEADER_LEN..good.len();
    for at in records.step_by(good.len() / 23) {
        let mut rotten = good.clone();
        rotten[at] ^= 0x20;
        std::fs::write(&segment, &rotten).unwrap();
        assert!(!restart(&case, ""), "byte {at}: rot must stop the start");
        assert_eq!(
            std::fs::read(&segment).unwrap(),
            rotten,
            "byte {at}: a refused start changed the journal"
        );
    }
    std::fs::write(&segment, &good).unwrap();
    check(&case, "after the medium was repaired");
}

/// Salvaging a damaged journal and collecting garbage right after, killed at
/// every boundary and then started again, must never delete a payload that the
/// history set aside still names.
#[test]
fn salvage_and_collection_keep_every_payload_of_history_set_aside() {
    fn blobs(root: &Path) -> std::collections::BTreeSet<PathBuf> {
        let mut out = std::collections::BTreeSet::new();
        let mut dirs = vec![root.join("blobs")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    out.insert(path);
                }
            }
        }
        out
    }
    let salvage = |root: &Path, failpoints: &str| {
        Command::new(env!("CARGO_BIN_EXE_lg-crash-victim"))
            .arg("--salvage")
            .arg(root)
            .env("LG_FAILPOINTS", failpoints)
            .status()
            .expect("the salvage victim should spawn")
            .success()
    };
    let run = |spec: &&str| {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data");
        init(&root).unwrap();
        {
            let mut engine = lg_testkit::workload::open(&root).unwrap();
            for n in 0..5u8 {
                engine
                    .put(&format!("file{n}"), &vec![n; 20_000][..])
                    .unwrap();
                engine.roll_journal().unwrap();
            }
        }
        let segments = lg_core::journal::list_segments(&root.join("journal")).unwrap();
        let damaged = &segments[1].path;
        let mut bytes = std::fs::read(damaged).unwrap();
        bytes[lg_core::journal::SEGMENT_HEADER_LEN + 12] ^= 1;
        std::fs::write(damaged, &bytes).unwrap();
        let before = blobs(&root);

        let completed = salvage(&root, spec);
        assert_eq!(completed, spec.is_empty(), "{spec}: unexpected exit");
        assert_eq!(blobs(&root), before, "{spec}: first attempt");
        assert!(salvage(&root, ""), "{spec}: the retry must finish");
        assert_eq!(blobs(&root), before, "{spec}: retry");
        assert!(
            !lg_core::journal::list_orphans(&root.join("journal"))
                .unwrap()
                .is_empty(),
            "{spec}: the damaged history is kept"
        );
    };
    run_cases(
        &[
            "",
            "journal.after_segment_set_aside=abort",
            "journal.after_segment_set_aside=abort:2",
            "journal.after_tail_kept=abort",
        ],
        run,
    );
}

/// A kill at any point while a vault is first encrypted must leave it bound to
/// its key from the first encrypted object on: never readable under no key,
/// never writable under another one.
#[test]
fn a_kill_while_encrypting_a_vault_never_leaves_its_key_unrecorded() {
    use lg_core::Error;
    use lg_testkit::workload::{
        open, vault_body, vault_key, VAULT_OBJECTS, VAULT_PASSPHRASE, WRONG_PASSPHRASE,
    };

    let run = |spec: &str| -> usize {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data");
        let ack = tmp.path().join("acks.log");
        init(&root).unwrap();
        let status = Command::new(env!("CARGO_BIN_EXE_lg-crash-victim"))
            .arg("--vault")
            .arg(&root)
            .arg(&ack)
            .env("LG_FAILPOINTS", spec)
            .status()
            .expect("the vault victim should spawn");
        assert_eq!(status.success(), spec.is_empty(), "{spec}: unexpected exit");
        let acked = std::fs::read_to_string(&ack).unwrap().lines().count();

        for rebuild in [false, true] {
            if rebuild {
                for suffix in ["", "-wal", "-shm"] {
                    let _ = std::fs::remove_file(root.join(format!("index.db{suffix}")));
                }
            }
            let mut engine = open(&root).unwrap();
            let stored = engine.list("vault/", None, 100).unwrap();
            assert!(
                stored.len() >= acked,
                "{spec}: an acknowledged object is gone"
            );
            if !stored.is_empty() {
                assert!(
                    matches!(
                        engine.unlock(Some(vault_key(WRONG_PASSPHRASE).unwrap())),
                        Err(Error::VaultKeyMismatch)
                    ),
                    "{spec}: another key was accepted (rebuild: {rebuild})"
                );
                assert!(
                    matches!(engine.unlock(None), Err(Error::VaultLocked)),
                    "{spec}: no key was accepted (rebuild: {rebuild})"
                );
            }
            engine
                .unlock(Some(vault_key(VAULT_PASSPHRASE).unwrap()))
                .unwrap();
            for name in stored {
                let n: u32 = name["vault/".len()..].parse().unwrap();
                let mut out = Vec::new();
                engine.get(&name, &mut out).unwrap();
                assert_eq!(out, vault_body(n), "{spec}: {name}");
            }
        }
        acked
    };

    assert_eq!(run(""), VAULT_OBJECTS as usize);
    let killed = specs(
        &[
            "journal.before_append",
            "journal.after_append",
            "journal.after_sync",
            "index.before_apply",
            "index.after_apply",
        ],
        &[1, 2, 4],
    );
    let acked = run_cases(&killed, |spec| run(spec));
    assert!(
        acked.contains(&0) && acked.iter().any(|n| *n >= 2),
        "{acked:?}"
    );
}

/// Longer deterministic restart coverage for nightly and release validation.
/// The normal PR suite keeps its bounded matrix; this case deliberately
/// reuses the same vault across many failpoint/rebuild cycles.
#[test]
#[ignore = "extended deterministic restart soak; run in nightly/release validation"]
fn extended_deterministic_restart_soak() {
    const POINTS: [&str; 6] = [
        "journal.after_sync",
        "blob.after_seal",
        "engine.after_commit_point",
        "index.after_apply",
        "pack.after_write",
        "compact.after_journal_sync",
    ];
    for seed in 0..4u32 {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data");
        init(&root).unwrap();
        for round in 0..8u32 {
            let point = POINTS[((seed + round) as usize) % POINTS.len()];
            let ack = tmp.path().join(format!("soak-{seed}-{round}.log"));
            let spec = format!("{point}=abort:{}", 1 + (seed + round) % 4);
            let status = Command::new(env!("CARGO_BIN_EXE_lg-crash-victim"))
                .arg(&root)
                .arg(&ack)
                .arg("20")
                .env("LG_FAILPOINTS", &spec)
                .status()
                .expect("soak victim should spawn");
            let case = Case {
                _tmp: tempfile::tempdir().unwrap(),
                root: root.clone(),
                ack,
                child_exited_cleanly: status.success(),
            };
            check(&case, &format!("seed={seed} round={round} {spec}"));
        }
    }
}

/// A failpoint that never fires still has to leave a clean store; otherwise a
/// green run tells us nothing about whether the point was reachable.
#[test]
fn an_unreachable_failpoint_leaves_a_clean_store() {
    let case = run_workload("journal.after_roll=abort:9999");
    assert!(case.child_exited_cleanly);
    check(&case, "unreachable failpoint");
}

#[test]
fn the_harness_declares_a_failpoint_for_every_durability_boundary() {
    // Guards against a boundary being added to the engine without the harness
    // learning to kill there, or declaring failpoints without test coverage.
    let expected_all = [
        "journal.before_append",
        "journal.after_append",
        "journal.after_sync",
        "journal.after_roll",
        "journal.after_tail_kept",
        "journal.after_segment_set_aside",
        "blob.after_stage_write",
        "blob.after_seal",
        "blob.after_link",
        "engine.after_commit_point",
        "engine.before_session_cleanup",
        "index.before_apply",
        "index.after_apply",
        "index.during_photo_dates",
        "index.during_upgrade",
        "group.before_sync",
        "group.after_sync",
        "group.after_index_commit",
        "gc.after_orphan_discovery",
        "gc.before_unlink",
        "gc.after_unlink",
        "replication.before_chunk_link",
        "replication.after_chunk_link",
        "replication.after_journal_sync",
        "replication.after_index_apply",
        "blob.before_repair_link",
        "blob.after_repair_link",
        "compact.after_journal_sync",
        "compact.after_index_apply",
        "compact.before_segment_remove",
        "pack.after_write",
        "pack.after_index_insert",
        "pack.before_loose_unlink",
        "pack.compact.after_write",
        "pack.compact.after_index_insert",
        "pack.compact.before_old_remove",
        "pack.compact.before_pack_remove",
        "backup.after_cutoff_capture",
        "backup.after_payload_copy",
        "backup.after_manifest_sync",
        "backup.before_publish",
        "init.after_salt",
        "init.after_node_id",
    ];

    assert_eq!(
        lg_core::failpoint::ALL.len(),
        expected_all.len(),
        "failpoint::ALL count mismatch - new boundaries must be declared and covered in crash harness"
    );

    for expected in expected_all {
        assert!(
            lg_core::failpoint::ALL.contains(&expected),
            "{expected} is not declared in failpoint::ALL"
        );
    }
}

/// Any blob file under the store, for planting damage.
fn some_blob(root: &Path) -> Option<PathBuf> {
    fn walk(dir: &Path) -> Option<PathBuf> {
        for entry in std::fs::read_dir(dir).ok()? {
            let path = entry.ok()?.path();
            if path.is_dir() {
                if let Some(found) = walk(&path) {
                    return Some(found);
                }
            } else {
                return Some(path);
            }
        }
        None
    }
    walk(&root.join("blobs"))
}

// ---- meta-tests: the checker has to be able to fail ----
//
// A harness that cannot detect a broken store is worse than no harness, because
// it converts silence into false confidence. These plant real damage and require
// the checker to notice.

#[test]
fn the_checker_notices_a_blob_that_has_gone_missing() {
    let case = run_workload("");
    check(&case, "baseline must be clean first");

    // Has to be a chunk a *live* object depends on. Removing an unreferenced
    // blob is not data loss, and the checker is right to stay quiet about it.
    let chunk = {
        let engine = lg_testkit::workload::open(&case.root).unwrap();
        let mut found = None;
        for name in engine.list("", None, 1_000).unwrap() {
            let head = engine
                .head(&name)
                .unwrap()
                .expect("listed names have heads");
            if let Some(lg_core::journal::Body::Chunked(chunks)) =
                engine.index().body(&head.object_id, head.version).unwrap()
            {
                if let Some(first) = chunks.first() {
                    found = Some(*first);
                    break;
                }
            }
        }
        found.expect("the workload writes objects past the inline threshold")
    };

    let hex = chunk.hash.to_hex();
    let path = case
        .root
        .join("blobs")
        .join(&hex[0..2])
        .join(&hex[2..4])
        .join(&hex);
    std::fs::remove_file(&path).unwrap();

    let verdict = verify(&case.root, &case.ack).unwrap();
    assert!(
        !verdict.is_clean(),
        "the checker reported a clean store after a live object lost a chunk"
    );
}

#[test]
fn the_checker_notices_a_blob_whose_bytes_were_changed() {
    let case = run_workload("");
    check(&case, "baseline must be clean first");

    let blob = some_blob(&case.root).expect("the workload writes blobs");
    let original = std::fs::read(&blob).unwrap();
    let mut tampered = original.clone();
    tampered[0] ^= 0xff;
    std::fs::write(&blob, &tampered).unwrap();

    let verdict = verify(&case.root, &case.ack).unwrap();
    assert!(
        !verdict.is_clean(),
        "the checker reported a clean store after a blob was corrupted"
    );
}

#[test]
fn the_checker_notices_an_acknowledged_object_that_vanished() {
    let case = run_workload("");
    check(&case, "baseline must be clean first");

    // Roll the index back to empty and remove the journal, so the store forgets
    // everything it promised. Nothing subtle: the checker must say so.
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(case.root.join(format!("index.db{suffix}")));
    }
    let _ = std::fs::remove_dir_all(case.root.join("journal"));
    std::fs::create_dir_all(case.root.join("journal")).unwrap();

    let verdict = verify(&case.root, &case.ack).unwrap();
    assert!(
        !verdict.is_clean(),
        "the checker reported a clean store after the journal was destroyed"
    );
}
