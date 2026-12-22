//! One program for all integration tests of this crate, because linking and
//! starting a separate one per file costs far more than the tests do.

mod integration;
mod object_names;
mod tls;
mod vfs;
mod webdav;
mod write_retry;
