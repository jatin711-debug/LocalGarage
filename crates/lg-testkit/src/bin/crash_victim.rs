//! Runs the workload until a failpoint kills it.
//!
//! Spawned by the crash tests as a real child process, because a real kill is
//! the only faithful model of power loss. Failpoints are armed through
//! `LG_FAILPOINTS` in the environment.

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: lg-crash-victim <data-dir> <ack-log> <object-count>");
        return ExitCode::from(64);
    }

    let objects: u32 = match args[3].parse() {
        Ok(n) => n,
        Err(_) => {
            eprintln!("object count must be a number");
            return ExitCode::from(64);
        }
    };

    match lg_testkit::workload::run(Path::new(&args[1]), Path::new(&args[2]), objects) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("victim failed: {e}");
            ExitCode::from(70)
        }
    }
}
