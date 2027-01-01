//! Power cuts: only what was flushed is certain to survive.

use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use lg_core::Result;
use lg_testkit::disk::Disk;
use lg_testkit::power::{Forget, Image, PowerLoss};
use lg_testkit::{verify, workload};

use super::{check_store, run_cases, Verdict};

/// Enough to overwrite, delete, deduplicate and pack.
const OBJECTS: u32 = 24;

type Workload = fn(&Disk, &Path, &Path) -> Result<()>;

struct Cuts {
    _tmp: tempfile::TempDir,
    power: Arc<PowerLoss>,
    images: Vec<Image>,
}

/// Run a workload on an initialized store and cut the power at every flush.
fn cut_everywhere(workload: Workload, forget: Option<Forget>) -> Cuts {
    let tmp = tempfile::tempdir().unwrap();
    let watched = tmp.path().join("watched");
    std::fs::create_dir(&watched).unwrap();
    let root = watched.join("data");
    let ack = tmp.path().join("ack.log");
    std::fs::write(&ack, "").unwrap();
    lg_core::engine::init(&root).expect("init should succeed");

    let images = tmp.path().join("images");
    let power = PowerLoss::watch(&watched, "data", &ack, &images, forget).unwrap();
    workload(&Disk::Watched(power.clone()), &root, &ack).expect("the workload itself is fine");
    Cuts {
        images: power.finish().unwrap(),
        power,
        _tmp: tmp,
    }
}

/// Recover an image and hold it to what was promised. Skips the rebuild and the
/// further use that [`check_store`] adds.
fn check_once(image: &Image, before: &str) -> Verdict {
    let context = &image.context;
    let verdict = verify(&image.dir.join("data"), &image.ack)
        .unwrap_or_else(|e| panic!("{before}{context}: {e}"));
    assert!(
        verdict.is_clean(),
        "{before}{context}\n  {}",
        verdict.violations.join("\n  ")
    );
    verdict
}

fn survives_every_cut(workload: Workload) {
    let cuts = cut_everywhere(workload, None);
    assert!(cuts.images.len() > 30, "only {} cuts", cuts.images.len());
    let attempts = run_cases(&cuts.images, |image| {
        let verdict = if image.flushed_only {
            check_store(&image.dir.join("data"), &image.ack, &image.context)
        } else {
            check_once(image, "")
        };
        verdict.completed
    });
    assert!(attempts.iter().any(|&completed| completed > 0));
}

#[test]
fn a_power_cut_never_loses_an_acknowledged_write() {
    survives_every_cut(|disk, root, ack| workload::run(disk, root, ack, OBJECTS));
}

#[test]
fn a_power_cut_never_loses_an_acknowledged_group() {
    survives_every_cut(workload::run_group_commit);
}

#[test]
fn a_power_cut_during_compaction_loses_nothing() {
    survives_every_cut(workload::run_compaction);
}

#[test]
fn a_power_cut_during_uploads_and_collection_loses_nothing() {
    survives_every_cut(|disk, root, ack| workload::run_hardening(disk, root, ack, false));
    survives_every_cut(|disk, root, ack| workload::run_hardening(disk, root, ack, true));
}

#[test]
fn a_power_cut_leaves_old_versions_whole_or_gone() {
    survives_every_cut(workload::run_versions);
}

/// The process dies first and the power goes later. What it had written but not
/// flushed is there for the next process to find, which must not promise
/// anything on the strength of it.
#[test]
fn a_power_cut_after_a_kill_loses_nothing_either() {
    /// Up to the first time small blobs are packed.
    const OBJECTS: u32 = 13;
    let first = cut_everywhere(
        |disk, root, ack| workload::run(disk, root, ack, OBJECTS),
        None,
    );
    let kills: Vec<usize> = (0..first.power.cuts()).collect();
    run_cases(&kills, |&kill| {
        let tmp = tempfile::tempdir().unwrap();
        let (watched, ack) = (tmp.path().join("watched"), tmp.path().join("ack.log"));
        let power = first
            .power
            .kill(kill, &watched, &ack, &tmp.path().join("images"))
            .unwrap();
        let disk = Disk::Watched(power.clone());
        workload::run_after_kill(&disk, &watched.join("data"), &ack, OBJECTS)
            .unwrap_or_else(|e| panic!("killed at {kill}: {e}"));
        for image in power.finish().unwrap() {
            check_once(&image, &format!("killed at {kill}, then "));
        }
    });
}

/// The tests above mean something only if a missing flush fails them. Leave out
/// one kind at a time: each must lose something that was acknowledged.
#[test]
fn a_missing_flush_is_noticed() {
    /// The path below the data directory, split.
    fn below(path: &Path) -> Vec<&str> {
        path.components()
            .skip(1)
            .filter_map(|part| match part {
                Component::Normal(part) => part.to_str(),
                _ => None,
            })
            .collect()
    }
    fn fan_out(part: &str) -> bool {
        part.len() == 2
    }
    let kinds: [(&str, Forget); 7] = [
        ("journal file", |is_dir, path| {
            !is_dir && below(path)[0] == "journal"
        }),
        ("journal directory", |is_dir, path| {
            is_dir && below(path) == ["journal"]
        }),
        ("blob file", |is_dir, path| {
            !is_dir && below(path)[0] == "staging"
        }),
        ("blob directory", |is_dir, path| {
            is_dir && matches!(below(path)[..], ["blobs", a, b] if fan_out(a) && fan_out(b))
        }),
        ("directory above a blob's", |is_dir, path| {
            is_dir && matches!(below(path)[..], ["blobs", a] if fan_out(a))
        }),
        ("pack file", |is_dir, path| {
            !is_dir && matches!(below(path)[..], ["blobs", "packs", _])
        }),
        ("pack directory", |is_dir, path| {
            is_dir && below(path) == ["blobs", "packs"]
        }),
    ];
    for (kind, forget) in kinds {
        let cuts = cut_everywhere(
            |disk, root, ack| workload::run(disk, root, ack, OBJECTS),
            Some(forget),
        );
        let noticed = AtomicBool::new(false);
        run_cases(&cuts.images, |image| {
            if noticed.load(Ordering::Relaxed) {
                return;
            }
            let clean =
                verify(&image.dir.join("data"), &image.ack).is_ok_and(|verdict| verdict.is_clean());
            if !clean {
                noticed.store(true, Ordering::Relaxed);
            }
        });
        assert!(noticed.into_inner(), "nothing missed the {kind} flush");
    }
}

/// A node whose first start was cut short either starts over or has all of its
/// identity: a `node_id` without its `SALT` would derive the wrong keys.
#[test]
fn a_power_cut_during_init_leaves_no_half_formed_identity() {
    let tmp = tempfile::tempdir().unwrap();
    let watched = tmp.path().join("watched");
    std::fs::create_dir(&watched).unwrap();
    let ack = tmp.path().join("ack.log");
    std::fs::write(&ack, "").unwrap();
    let images = tmp.path().join("images");
    let power = PowerLoss::watch(&watched, "data", &ack, &images, None).unwrap();
    let disk = Disk::Watched(power.clone());
    let node = lg_core::engine::init_with(&watched.join("data"), &disk).unwrap();

    let images = power.finish().unwrap();
    for Image { dir, context, .. } in &images {
        let root = dir.join("data");
        if root.join("node_id").exists() {
            let found = std::fs::read_to_string(root.join("node_id")).unwrap();
            assert_eq!(found, node.to_string(), "{context}");
            let salt = std::fs::read(root.join("SALT")).unwrap();
            assert_eq!(
                salt,
                std::fs::read(watched.join("data/SALT")).unwrap(),
                "{context}"
            );
        } else {
            lg_core::engine::init(&root).unwrap_or_else(|e| panic!("{context}: {e}"));
        }
        workload::open(&root).unwrap_or_else(|e| panic!("{context}: {e}"));
    }
    let finished = &images[images.len() - 2];
    assert!(
        finished.dir.join("data/node_id").exists(),
        "{}",
        finished.context
    );
}
