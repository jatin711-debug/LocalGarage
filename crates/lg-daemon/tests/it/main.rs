//! One program for all integration tests of this crate, because linking and
//! starting a separate one per file costs far more than the tests do.

mod api;
mod authz;
mod contract;
mod drop_test;
mod faces;
mod hardening;
mod nat_test;
mod p2p;
mod photo_dates;
mod replication;
mod semantic_search;
mod slow_clients;
mod tls_test;
