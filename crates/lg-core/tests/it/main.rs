//! One program for all integration tests of this crate, because linking and
//! starting a separate one per file costs far more than the tests do.

mod blob;
mod chunk;
mod compat;
mod crypto_scheme;
mod engine;
mod filesystem;
mod index;
mod journal;
mod pack;
mod restore_drill;
