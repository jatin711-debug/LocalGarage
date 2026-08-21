# `lg-tui`

`lg-tui` is the LocalGarage operator console. It is deliberately a client of
the daemon API rather than a second storage implementation: it never opens the
data directory and it never becomes a durability boundary.

## Secure connection

```text
lg-tui https://storage.example:7700 --token <TOKEN> --ca-cert ./node-ca.pem
```

Certificate validation is enabled by default. Use `--ca-cert` for a LocalGarage
CA or another operator-managed root. `--insecure` disables certificate
validation and is intended only for a deliberately trusted development endpoint.
The client uses bounded connect/request timeouts and one reusable connection
pool for the process.

## Views and controls

- Explorer: browse, filter, preview, upload, download, and tombstone objects.
- Operations: run authenticated pack, scrub, GC, and journal-compaction passes.
- Metrics: distinguish remote node health/Prometheus counters from local TUI-host
  CPU, RAM, and disk telemetry.
- Launcher: generate a safer daemon command with TLS and authentication enabled
  by default.
- Reference: browse CLI command guidance.

Use `1`–`5` or `Tab` to switch views, `j/k` or arrow keys to navigate, `/` to
filter, `R` to refresh, and `?` for the complete keymap. Refreshes are
coalesced, and rendering does not perform network or blocking filesystem work.

The token panel copies a real `lg token mint <DATA_DIR> ...` command for the
daemon host. The P2P panel copies a real `lg p2p ticket <DATA_DIR> ...` command
only as guidance; tickets must be minted by the daemon and require HTTPS plus
certificate fingerprint pinning. The TUI never invents usable credentials or
tickets.
