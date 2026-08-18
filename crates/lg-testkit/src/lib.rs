//! The crash harness.
//!
//! DESIGN.md says the harness is the product and the daemon is the thing it
//! validates. This crate is that harness: a deterministic workload, an oracle
//! recording what the engine promised, and a checker that holds it to those
//! promises after the process has been killed at an arbitrary point.
//!
//! The kill is a real one. Failpoints call [`std::process::abort`], so no
//! destructor runs, no buffer is flushed, and nothing gets a chance to tidy up.
//! A graceful shutdown would prove nothing about power loss.

pub mod oracle;
pub mod verify;
pub mod workload;

pub use verify::{verify, verify_and_reuse, Verdict};
