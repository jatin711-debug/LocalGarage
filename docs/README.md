# LocalGarage documentation

LocalGarage is easiest to understand as a small storage operating system:

1. immutable bytes live in a content-addressed blob store;
2. durable logical decisions live in an append-only journal;
3. SQLite, thumbnails, sessions, and metrics make those decisions fast to use;
4. every client—CLI, SDK, WebDAV, embedded UI, desktop UI, and TUI—uses the
   same daemon contracts.

## Start here

- [Architecture guide](ARCHITECTURE.md) — the complete runtime map, data flow,
  failure behavior, and deployment model.
- [Updating](UPGRADING.md) — how to update, check a download, and go back.
- [API](API.md) — the contract for everything that talks to the daemon.
- [What stays the same](COMPATIBILITY.md) — promises for vaults, API and commands,
  and the list of what is experimental.
- [Locked design](../DESIGN.md) — the normative architecture and decisions.
- [Agent guide](../AGENTS.md) — repository invariants and contribution rules.
- [Production hardening plan](PRODUCTION_HARDENING_PLAN.md) — what is left for 1.0,
  and what was done to get there.
- [Threat model](THREAT_MODEL.md) — what can be attacked, and what is known to be
  open.
- [Web clients](../web/README.md) — embedded Preact and PC React/Vite/Bun
  workflows.
- [`lg-tui`](../crates/lg-tui/README.md) — operator console behavior and secure
  connection rules.
- [Cloudflare Tunnel profile](../ops/cloudflared/README.md) — the production
  topology for publishing a dashboard and daemon safely.
- [End-to-end smoke test](../e2e-smoke.ps1) — the Windows automation path for
  the authenticated multi-user API and web application.

## The shortest useful mental model

```text
bytes become durable in blobs/
       ↓
logical ownership and object state become durable in journal/
       ↓
index.db and cache/ are rebuilt or regenerated views
```

If an implementation detail cannot be reconstructed from `journal/` and the
self-verifying payloads under `blobs/`, it must be treated as disposable or it
does not belong in the authoritative storage path.

## Reading the diagrams

The architecture guide uses Mermaid diagrams. GitHub, GitLab, and many Markdown
previewers render them directly. In an editor without Mermaid support, the
diagram source remains readable inside each fenced `mermaid` block; no external
CDN, font, or runtime is required by LocalGarage itself.

The diagrams intentionally show the journal fsync as a visible boundary. That
is the point at which a write becomes acknowledged—not the SQLite transaction,
not a thumbnail, not an HTTP response generated before the commit, and not a
replica that has merely received bytes.

