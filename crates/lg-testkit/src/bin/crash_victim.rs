//! Runs the workload until a failpoint kills it.
//!
//! Spawned by the crash tests as a real child process, because a real kill is
//! the only faithful model of power loss. Failpoints are armed through
//! `LG_FAILPOINTS` in the environment.

use std::path::Path;
use std::process::ExitCode;

use lg_testkit::disk::Disk;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 3 && args[1] == "--init" {
        match lg_core::engine::init(Path::new(&args[2])) {
            Ok(_) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("init victim failed: {e}");
                ExitCode::from(70)
            }
        }
    } else if args.len() == 3 && args[1] == "--salvage" {
        match lg_testkit::workload::run_salvage(Path::new(&args[2])) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("salvage victim failed: {e}");
                ExitCode::from(70)
            }
        }
    } else if args.len() == 4 && args[1] == "--replica" {
        match lg_testkit::workload::run_replication(Path::new(&args[2]), Path::new(&args[3])) {
            Ok(_) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("replica victim failed: {e}");
                ExitCode::from(70)
            }
        }
    } else if args.len() == 4 && args[1] == "--backup" {
        match lg_testkit::workload::run_backup(Path::new(&args[2]), Path::new(&args[3])) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("backup victim failed: {e}");
                ExitCode::from(70)
            }
        }
    } else if args.len() == 4 && args[1] == "--group" {
        match lg_testkit::workload::run_group_commit(
            &Disk::Real,
            Path::new(&args[2]),
            Path::new(&args[3]),
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("group commit victim failed: {e}");
                ExitCode::from(70)
            }
        }
    } else if args.len() == 4 && args[1] == "--configs" {
        match lg_testkit::workload::run_configs(
            &Disk::Real,
            Path::new(&args[2]),
            Path::new(&args[3]),
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("config victim failed: {e}");
                ExitCode::from(70)
            }
        }
    } else if args.len() == 4 && args[1] == "--vault" {
        match lg_testkit::workload::run_vault(&Disk::Real, Path::new(&args[2]), Path::new(&args[3]))
        {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("vault victim failed: {e}");
                ExitCode::from(70)
            }
        }
    } else if args.len() == 4 && args[1] == "--versions" {
        match lg_testkit::workload::run_versions(
            &Disk::Real,
            Path::new(&args[2]),
            Path::new(&args[3]),
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("versions victim failed: {e}");
                ExitCode::from(70)
            }
        }
    } else if args.len() == 4 && args[1] == "--compaction" {
        match lg_testkit::workload::run_compaction(
            &Disk::Real,
            Path::new(&args[2]),
            Path::new(&args[3]),
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("compaction victim failed: {e}");
                ExitCode::from(70)
            }
        }
    } else if args.len() == 4 && (args[1] == "--hardening" || args[1] == "--hardening-packed") {
        match lg_testkit::workload::run_hardening(
            &Disk::Real,
            Path::new(&args[2]),
            Path::new(&args[3]),
            args[1] == "--hardening-packed",
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("hardening victim failed: {e}");
                ExitCode::from(70)
            }
        }
    } else if args.len() == 4 {
        let objects: u32 = match args[3].parse() {
            Ok(n) => n,
            Err(_) => {
                eprintln!("object count must be a number");
                return ExitCode::from(64);
            }
        };

        match lg_testkit::workload::run(
            &Disk::Real,
            Path::new(&args[1]),
            Path::new(&args[2]),
            objects,
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("victim failed: {e}");
                ExitCode::from(70)
            }
        }
    } else {
        eprintln!("usage: lg-crash-victim <data-dir> <ack-log> <object-count>");
        eprintln!("   or: lg-crash-victim --replica <primary-dir> <replica-dir>");
        eprintln!("   or: lg-crash-victim --backup <data-dir> <backup-root>");
        eprintln!("   or: lg-crash-victim --hardening <data-dir> <ack-log>");
        eprintln!("   or: lg-crash-victim --compaction <data-dir> <ack-log>");
        eprintln!("   or: lg-crash-victim --group <data-dir> <ack-log>");
        eprintln!("   or: lg-crash-victim --versions <data-dir> <ack-log>");
        eprintln!("   or: lg-crash-victim --vault <data-dir> <ack-log>");
        ExitCode::from(64)
    }
}
