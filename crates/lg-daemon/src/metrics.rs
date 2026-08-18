//! Counters, rendered as Prometheus text.
//!
//! Hand-rolled rather than pulled from a metrics framework: seven atomics do not
//! justify a dependency in a binary that has to run comfortably on a Raspberry
//! Pi.

use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Default)]
pub struct Metrics {
    pub requests: AtomicU64,
    pub puts: AtomicU64,
    pub gets: AtomicU64,
    pub deletes: AtomicU64,
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
    pub errors: AtomicU64,
}

impl Metrics {
    pub fn incr(counter: &AtomicU64, by: u64) {
        counter.fetch_add(by, Ordering::Relaxed);
    }

    pub fn render(&self, node_id: &str, uptime_secs: u64) -> String {
        let mut out = String::with_capacity(1024);
        let load = |c: &AtomicU64| c.load(Ordering::Relaxed);

        let _ = writeln!(
            out,
            "# HELP lg_uptime_seconds Seconds since this process started."
        );
        let _ = writeln!(out, "# TYPE lg_uptime_seconds gauge");
        let _ = writeln!(out, "lg_uptime_seconds{{node=\"{node_id}\"}} {uptime_secs}");

        for (name, help, value) in [
            (
                "lg_requests_total",
                "Requests handled.",
                load(&self.requests),
            ),
            ("lg_puts_total", "Objects committed.", load(&self.puts)),
            ("lg_gets_total", "Objects served.", load(&self.gets)),
            (
                "lg_deletes_total",
                "Objects tombstoned.",
                load(&self.deletes),
            ),
            ("lg_bytes_in_total", "Bytes accepted.", load(&self.bytes_in)),
            ("lg_bytes_out_total", "Bytes served.", load(&self.bytes_out)),
            (
                "lg_errors_total",
                "Requests answered with an error.",
                load(&self.errors),
            ),
        ] {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} counter");
            let _ = writeln!(out, "{name}{{node=\"{node_id}\"}} {value}");
        }

        out
    }
}
