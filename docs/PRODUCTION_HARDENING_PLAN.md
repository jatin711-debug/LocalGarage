# Production hardening plan

This plan turns the locked architecture in [`../DESIGN.md`](../DESIGN.md) into a
sequence of reviewable changes. Correctness and recovery work is deliberately
separated from performance and frontend work: a scalability patch must not make
an acknowledged object less durable or the journal less authoritative.

## Delivery rules

- Every change is small enough to review and revert independently.
- Write-path, replay, GC, backup publication, and compaction changes receive a
  real crash-injection test.
- Security boundaries receive negative authorization and trust tests, not only
  successful-path tests.
- SDKs and both frontends consume the daemon API; they never duplicate
  authorization, quota, upload, or storage decisions.
- Documentation labels features as implemented, experimental, or planned.
- No scalability change moves the commit point away from journal fsync.

A checked item names the commit that did it where that helps; an open item that
is partly done says what is left.

## What is left for 1.0

1.0 is a **single node**. Until it is out, no features are added: only fixes,
tests, and documentation ([`COMPATIBILITY.md`](COMPATIBILITY.md) lists what is
experimental and does not hold 1.0 up).

Done in 0.12: acknowledged files survive a damaged journal tail, a wrong
passphrase, a rotten backup source, and a crash followed by a power cut; slow and
hostile clients cannot take the daemon away from the others; replaced versions
are kept and expire; the API and the vault format have a written contract with
tests; downloads are tested, and can be checked and taken back.

- [ ] **Soak on real hardware.** `scripts/soak.py` for at least a week each on a
      Raspberry Pi with an SD card or USB disk, a Windows PC, and a Linux server,
      with the power really cut several times.
- [ ] **External security review** of authentication, the HTTP surface, Drop links
      and encryption, starting from [`THREAT_MODEL.md`](THREAT_MODEL.md).
- [ ] **Decide whether an encrypted vault should hide the hashes of its files.**
      Today the journal has the plain BLAKE3 of every object, so whoever can read
      the vault can tell whether it holds a file they already have. A keyed hash
      would hide that, and would change `content_hash` and the `ETag` of encrypted
      vaults in the API, which is not possible within 1.x.
- [ ] One release candidate that runs for a month without a fix to the write path,
      replay, GC or compaction.
- [ ] Measured limits: how many files, accounts and clients a Raspberry Pi and a PC
      can serve.

## Phase 0 — release blockers

### Trust and authorization

- [x] Validate normal HTTPS certificates by default in the Rust SDK and CLI.
- [x] Enforce the SHA-256 certificate fingerprint carried by `lg://` URIs.
- [x] Keep certificate bypass behind an explicit `--insecure`/dangerous API.
- [x] Enforce `objects:read` and `objects:write` bearer-token scopes.
- [x] Restrict Magic Drop token management to administrators until Drop records
      carry an owner and owner-scoped prefix.
- [x] Restrict pack, scrub, GC, compaction, and promotion controls to administrators.
- [x] Add cross-account authorization tests for objects, sessions, Trash,
      WebDAV, Drop tokens, admin operations, and diagnostics. (4117670, which
      also confined Drop links to their prefix and CSRF-checked scrub)
- [x] Complete a threat-model review of browser sessions, CSRF, bearer tokens,
      Cloudflare proxying, P2P tickets, and secret redaction.
      ([`THREAT_MODEL.md`](THREAT_MODEL.md), 14b3dea, which fixed F1, F2, F6
      and F8)
- [x] Fix the medium threat-model findings: F3 (no `Secure` cookie behind
      Cloudflare) and F4 (login lockout evictable) in 524603d, F5 (WebDAV
      bridge has no authentication) in bb46bb8.
- [ ] Address the remaining low and informational findings in the threat model. Left
      for a single node: F7 (somebody who knows a name can keep its password
      sign-in on hold), F9 (tokens do not expire), F18 (secrets as arguments),
      F24 to F26.

### Recovery and backup

- [x] Move large backup copy/hash buffers off the thread stack.
- [x] Make backup failpoint tests prove that the named failpoint fired, rather
      than accepting any abnormal child exit.
- [x] Add a no-failpoint child backup/verify test on every supported platform.
- [x] Exercise backup, verify, restore, index deletion, replay, and full scrub as
      one release test using a backup destination on another filesystem when CI
      permits it. (f3d07fc; CI points `LG_RESTORE_DRILL_TARGET` at `/dev/shm`)
- [x] Define the API outcome for “journal committed, index materialization
      failed”; require or automatically generate idempotency keys in SDK writes.
      (2d84bbc: `index_behind` says `"committed": true`; the SDKs send a key
      with every buffered put and re-send it by key)

### Honest operations

- [x] Stop reporting a successful UPnP mapping until an IGD `AddPortMapping`
      request has actually succeeded; retain direct LAN and explicit tunnel
      workflows.
- [x] Implement the init-time local-filesystem capability checks from
      `DESIGN.md` and report limitations in diagnostics. (64b9877)
- [ ] Reconcile README, architecture, CLI/TUI help, and API output with shipped
      behavior. Done: the idempotency header, the error kinds, the GC grace
      period, the TUI's CLI reference (fb7b52e), and account errors that
      were 500s (2bc8da2). Left: a full pass over `docs/ARCHITECTURE.md`.

## Phase 1 — durability and operational completeness

- [x] Add production checkpoint emission and test replay from every checkpoint
      boundary. (58aab11; replay is tested resumed after every record)
- [x] Implement the locked journal retention floor, including slowest follower
      acknowledgement and the 24-hour/1-GiB minimum. (f2c5200)
- [x] Make GC dry-run the safe initial/operator default and expose the same
      semantics in CLI, TUI, and API. (86b9158; the daemon's hourly
      background collection still applies, with the 30-day grace period)
- [x] Make account quota admission use the replacement delta, not the full
      object size, and reserve quota atomically across concurrent uploads.
      (de9d334; the budget is rechecked at commit under the engine, and inside
      a group commit each commit sees the usage of the ones before it)
- [x] Add quota/replacement/concurrency crash tests proving journal replay
      reconstructs the same usage. (1cf399b: the group-commit crash workload
      replaces differently sized objects across two owners; the verifier
      compares per-owner usage with the bytes it reads back, before and
      after a journal-only rebuild. 7a6f501 races two replacements at the
      daemon's quota boundary)
- [ ] Add scheduled external backup retention, restore drills, and explicit
      same-disk warnings. The restore drill exists as a test (f3d07fc), not as
      an operator command.
- [ ] Add journal/frame/chunker/manifest property tests and fuzz targets.
- [ ] Add long-running crash/restart, ENOSPC, corrupt-frame, wrong-key, and
      interrupted-upgrade scenarios. Done: power cuts at every flush, damaged
      tails, wrong keys, and updating and going back between releases. A disk
      filled to the last byte was tried by hand: nothing is lost, and a node that
      could not write its journal works again after a restart. Left: a test for
      that, `GET /v1/health` saying so until then, and a crash during an update.

## Phase 2 — scalable single-node execution

The target shape preserves one logical writer while moving payload work out of
its critical section:

```text
bounded HTTP streams -> concurrent stage/hash workers -> durable blobs
                                                |
                                                v
                                     bounded commit requests
                                                |
                                                v
                         one writer actor + real group journal fsync
```

- [ ] Replace the request-held global engine mutex with a bounded writer actor.
      Commits now go through a group committer (7e0b05a) whose leader runs
      each batch under the engine; reads and maintenance still take the mutex.
- [x] Keep chunk bytes out of the commit actor; enqueue only manifests and
      durability/control metadata. (f05c5e6)
- [x] Implement real group commit without acknowledging before the shared
      journal fsync. (7e0b05a)
- [x] Add crash cases for every queue/worker/fsync/index boundary. (7e0b05a:
      before the shared sync, after it, after the index commit, and the
      journal, index and blob boundaries mid-group)
- [x] Introduce a bounded SQLite read pool rather than opening a connection per
      detached query. (f45104c)
- [ ] Move searchable list filters into indexed SQLite queries with stable
      keyset pagination. Prefix listing is keyset-paged; the kind, MIME, date,
      size and text filters still run in the daemon over each page.
- [ ] Run scrub, packing, GC, and compaction as rate-limited jobs that do not
      hold the writer for an entire scan. Scrub no longer holds the engine
      (805f24e); the others still do.
- [ ] Add bounded replication concurrency, request/connect timeouts, retry
      budgets, and backpressure.
- [ ] Establish reproducible latency, throughput, memory, and million-object
      catalog benchmarks before and after each optimization.

## Phase 3 — SDK and API production contract

- [x] Publish an API contract and compatibility policy. ([`API.md`](API.md),
      [`COMPATIBILITY.md`](COMPATIBILITY.md), checked by
      `crates/lg-daemon/tests/it/contract.rs`)
- [x] Make Rust, Python, and TypeScript URI/TLS behavior consistent; transports
      unable to enforce a fingerprint reject pinned URIs with guidance.
- [ ] Add explicit connect/request timeouts, cancellation, retry classification,
      idempotency helpers, and streaming file APIs to every applicable SDK.
      Retry classification and idempotency keys for buffered puts are done
      (2d84bbc).
- [x] Remove platform-specific executable assumptions from integration tests.
- [x] Run the Rust, Python, and TypeScript SDK integration suites in CI.
- [ ] Consolidate client integration tests onto one reusable daemon fixture.
- [ ] Add package metadata, changelogs, examples, and release automation for
      crates.io, PyPI, and npm.

## Phase 4 — frontend quality and performance

- [ ] Profile the embedded Preact and desktop React clients before changing
      rendering behavior; record bundle size and interaction baselines.
- [ ] Share generated API types and request/error handling between both clients.
- [ ] Virtualize large object grids and tables; avoid rendering or decoding
      off-screen media.
- [x] Abort stale list and Trash requests and debounce server searches/filters.
- [x] Lazy-decode thumbnails and avoid eager video metadata requests for every grid card.
- [x] Memoize timeline grouping/date formatting and React object cards; use set-based selection lookups.
- [x] Remove expensive mobile backdrop blur and per-card entrance animation from hot scrolling paths.
- [ ] Bound thumbnail/object URL caches and always revoke browser object URLs.
- [ ] Add optimistic UI only where daemon idempotency makes rollback unambiguous.
- [ ] Add keyboard navigation, focus management, reduced-motion, mobile layout,
      loading skeleton, offline, and error-recovery tests.
- [ ] Add browser E2E coverage for onboarding, mandatory password changes,
      upload/resume/cancel, Trash, Drop, admin quota, and session expiry.
- [x] Enforce raw embedded and desktop bundle-size budgets in CI.
- [ ] Add Lighthouse performance and accessibility budgets in CI.

## Phase 5 — distribution and supply chain

- [x] Add the repository license texts promised by package metadata and README.
- [ ] Pin and periodically update the supported Rust toolchain.
- [x] Run web typechecks/builds and SDK integration tests in CI.
- [ ] Run dependency audit/deny and the authenticated browser E2E smoke test in CI.
- [x] Produce Linux x86-64/ARM64, Windows x86-64, and macOS artifacts for both chips,
      each started and tried before it is published (Apple Silicon is only built).
- [ ] Publish checksums, signatures, SBOMs, and build provenance. Checksums, signed
      provenance and licenses are done; SBOMs and signed Windows and macOS programs
      are not.
- [x] Add systemd, launchd, and Windows installation, upgrade and rollback paths,
      including data-format compatibility tests. (`lg service generate`,
      [`UPGRADING.md`](UPGRADING.md), `scripts/compat.sh`)

## Release gates

The gates for 1.0 are at the top, under "What is left for 1.0". Phases 2 to 4 are
about scale and comfort; what is open there does not hold 1.0 up.
