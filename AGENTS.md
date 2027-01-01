# AGENTS.md

Instructions for AI coding agents working in this repository.

**Read [DESIGN.md](DESIGN.md) before writing any code.** It is the locked
architecture. This file tells you how to work; that file tells you what to build.

---

## What this is

LocalGarage is a single-binary Rust daemon that turns an ordinary machine into a
durable network storage endpoint. Content-addressed chunks, an append-only
journal as the source of truth, and a derived SQLite index.

**Status: on the way to 1.0, which is a single node.** Until then there is a
feature freeze: fixes, tests and documentation only. What is left is at the top of
[docs/PRODUCTION_HARDENING_PLAN.md](docs/PRODUCTION_HARDENING_PLAN.md).

Two documents are promises to users. A change that breaks one of them is wrong,
even if nothing in the code complains:

- [docs/API.md](docs/API.md) — requests, fields, statuses and error kinds. Add to it
  in the same change that adds to the API.
- [docs/COMPATIBILITY.md](docs/COMPATIBILITY.md) — vaults, commands, and what is
  experimental. Never change a file in `crates/lg-core/tests/fixtures/`.

Say what changes for users in [CHANGELOG.md](CHANGELOG.md), in the same change.

The layout below is the active codebase architecture.

The embedded dashboard is built ahead of time with local Preact components. It
is the dependency-light UI for Termux, mobile browsers, and the single-binary
fallback: shadcn-style primitives and CSS tokens are preferred so React,
Vite, and desktop-only dependencies never enter the daemon bundle. PC
deployments may explicitly run the enhanced React desktop client under
`web/desktop`, built with Vite and served by Bun or Deno; Bun is preferred and
Deno is the Android/Termux fallback when Bun is unavailable. It must use the
same API and must not duplicate authorization, storage, or upload logic.
Administrator
account creation returns a one-time temporary password;
`must_change_password` is a security boundary enforced by the daemon, not
merely a frontend state.
When published through Cloudflare Tunnel, the daemon and desktop runtime remain
loopback-only origins. Production uses `desktop:serve` or the Deno adapter with
a built bundle;
the Vite development server is not a tunnel origin. API responses are private
by default, and Cloudflare cache bypass rules for `/v1/*` are part of the
deployment contract.

## Prime directive

> Correctness first, simplicity second, performance third.

When these conflict, the order is not negotiable. A patch that makes the write
path faster and the recovery path harder to reason about is a regression.

---

## Hard invariants — never break these

These are not style preferences. A change that violates one is wrong even if it
compiles, passes tests, and looks better.

1. **The commit point is the journal fsync.** Nothing else acknowledges a write.
   Never return success to a client before the commit record is durable.
2. **Data before metadata.** Every chunk an object references must be durable in
   `blobs/` before the commit record referencing it is appended.
3. **`index.db` is derived.** Never store anything in it that cannot be
   reconstructed from the journal — with the single documented exception of
   upload sessions, which are node-local and disposable.
4. **Replay is idempotent.** Applying a record and advancing `last_applied_lsn`
   happen in the same index transaction. Always.
5. **Never stream unverified bytes.** Verify a chunk against its BLAKE3 hash
   before any of it reaches the client. On mismatch, return an error — never the
   corrupt bytes, never a truncated response that looks successful.
6. **GC never unlinks in the same transaction that drops a reference.** Deletes
   go through the tombstone table with a grace period, and any transaction that
   references a tombstoned chunk resurrects it atomically.
7. **No bytes pass through the commit engine.** It is a control plane. If you
   find yourself wrapping the upload stream in it, stop — the design is being
   violated.
8. **The journal is append-only.** Records are never edited in place. Compaction
   copies live records forward into new segments and drops the originals.

### The delete test

Any change must preserve this property: stop the node, delete `index.db` and
everything under `staging/`, restart — and lose nothing but in-flight uploads.

If your change makes that untrue, it is wrong.

---

## Where truth lives

| Path | Authority | Safe to delete? |
|---|---|---|
| `journal/` | Authoritative logical history | **No — loss is fatal** |
| `blobs/` | Self-verifying immutable payloads | No, but loss is bounded and legible |
| `index.db` | Materialized view + node-local sessions | Yes — rebuilds on restart |
| `staging/` | Transient | Yes — swept every boot |

---

## Active layout

```
crates/
├── lg-core/        journal, blob store, chunker, commit engine, index
├── lg-daemon/      axum API, TLS, auth, background workers
├── lg-cli/         the lg binary
├── lg-sdk/         Rust client
├── lg-tui/         interactive terminal dashboard & visual launcher
└── lg-testkit/     crash harness, failpoints, invariant checker
```

### TUI production rules

`lg-tui` is an operator console, not a second storage engine. It must use one
bounded HTTP client for its lifetime, validate TLS by default, and only permit
`--insecure` as an explicit development choice. Refreshes and host telemetry run
outside the render loop and are coalesced so a slow node cannot create an
unbounded task backlog. Object filtering is cached and redraws are state-driven.

The TUI must never invent credentials, tickets, or node telemetry. Token and
P2P actions provide commands or guidance for minting real values on the daemon
host; P2P tickets require HTTPS and certificate pinning. Admin buttons invoke
authenticated daemon endpoints, and every terminal mode change must have a
cleanup path that restores the user's terminal after errors or interrupts.

`lg-core` must not depend on `axum`, `tower`, or anything HTTP. The storage
engine is testable without a server, and keeping that true is what makes the
crash harness cheap to run.

---

## Commands

All wired up and enforced in CI:

```
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
cargo test -p lg-testkit --profile crash    crash-injection suite
bash scripts/compat.sh <older lg> <newer lg>    update a vault and take it back
```

---

## Rust conventions

- Edition 2021, stable toolchain, `rustfmt` defaults.
- **No `unwrap()` or `expect()` in library code.** Tests and `main` are fine.
  An `unwrap` in the write path is a crash-on-corruption waiting to happen.
- Errors: `thiserror` in libraries, `anyhow` at the binary boundary.
- **Never `unwrap` a lock or panic while holding one** in the commit path. A
  poisoned mutex there takes down durability.
- Blocking file I/O goes through `spawn_blocking` with large buffers. Do not
  call `std::fs` directly from an async context, and do not use `tokio::fs` in
  hot loops — it is `spawn_blocking` per call.
- All platform-specific durability behaviour goes behind the `Durability` trait.
  No `#[cfg(windows)]` scattered through the engine.
- `tracing` for logs, structured fields not string interpolation. `metrics` for
  counters.
- Public API surface gets doc comments explaining the *durability contract*, not
  just the signature.

---

## Testing requirements

**Any change touching the write path, replay, GC, or compaction requires a
crash-injection test.** Not a unit test — a test that kills the process at a
failpoint and asserts the invariants hold on restart. A kill leaves the page
cache intact, so it says nothing about a missing `fsync`: new flushes, and new
state that recovery relies on, also belong in a workload run by
`lg-testkit/tests/crash/power.rs`.

The two assertions that matter:

- No acknowledged object is ever missing, partial, or corrupt.
- No unacknowledged object ever appears half-formed.

Property tests belong on the chunker, the frame codec, and the manifest
round-trip. Snapshot tests on the API responses.

If you cannot figure out how to test a durability change, say so and stop.
Do not ship it untested and note it in a comment.

---

## Do not

- **Do not add S3 compatibility.** Its absence is a decision, not a gap. See
  DESIGN.md.
- **Do not add distributed consensus, Raft, or erasure coding.** Not in scope,
  not on the roadmap.
- **Do not add Pingora.** Axum is the server; the bottleneck is disk and hashing.
- **Do not add bao / bao-tree.** DESIGN.md explains why subtree hashes are
  incompatible with dedup here.
- **Do not switch the index engine** away from SQLite without editing DESIGN.md
  first and stating why.
- **Do not change the constants** in the "Constants to fix" table without a note
  on what it costs — several of them change the replication protocol.
- **Do not add dependencies casually.** This ships as a single binary to
  Raspberry Pis. Every crate is weight. Justify it in the PR description.
- **Do not silently widen scope.** If a task turns out to need a design change,
  stop and say so rather than making the change quietly.

---

## Review checklist for durability-affecting changes

Before proposing a change to `lg-core`, answer these in the PR description:

1. Where is the commit point in this code path, and can a client observe success
   before it?
2. What is on disk if the process dies at each await point in this function?
3. Does replay of the resulting journal produce the same index state, twice?
4. Does this change what `rebuild-index` reconstructs?
5. Does it hold on Windows, where there is no directory fsync?
6. Which failpoint covers it?

If you cannot answer all six, the change is not ready.

---

## When in doubt

Say what you are unsure about and stop. In a storage engine, a wrong guess that
compiles is worse than a question — it produces a system that appears to work
and loses data under conditions nobody tested.

---

*Claude Code users: create a `CLAUDE.md` containing `See AGENTS.md` so both tools
read the same rules.*
