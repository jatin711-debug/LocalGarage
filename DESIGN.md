# LocalGarage System Architecture
This document describes the locked architecture for LocalGarage.
Anything not written here is not decided. Anything written here changes only by
editing this file first.

**1.0 is a single node.** What has to be right for it is the vault, the daemon,
the API and the clients. Replication, P2P, mounting and the AI features exist,
are off by default, and are *experimental*: they keep working, but nothing may
depend on them, and a change that makes them nicer never makes the single node
worse. [docs/COMPATIBILITY.md](docs/COMPATIBILITY.md) lists them and says what
stays the same within 1.x; [docs/API.md](docs/API.md) is the API contract.

---

## What this is

A single-binary daemon that turns an ordinary machine — Windows PC, Linux box,
macOS, NAS, Raspberry Pi — into a durable network storage endpoint.

```
lg init D:\Storage
lg serve D:\Storage --bind 192.168.1.20:7700 --tls
→ https://192.168.1.20:7700
```

Other devices and apps on the LAN store and retrieve objects through a REST API
or the Rust SDK. The application-facing API is identical whether there is one
node or several.

**The pitch:** SQLite for network storage. Install it, point it at a disk, get an
endpoint, stop thinking about storage.

**What that pitch obligates us to:** SQLite is trusted because of its test rig,
not its API. The crash-injection harness is the product. The daemon is the thing
it validates.

## Prime directive

> Correctness first, simplicity second, performance third.

When these conflict, the order is not negotiable.

## Non-goals for v0.1

Multi-node replication · distributed consensus · erasure coding · S3
compatibility · encryption at rest · compression · content-defined chunking ·
search · mobile as a storage node (mobile is a client) · multi-tenancy · web UI
beyond a read-only status page.

**S3 is not a deferred feature. It is a deliberate absence.** Because we do not
speak S3, we own the client side: the SDK and the CLI are core deliverables, not
accessories. If an app developer cannot be storing bytes five minutes after
installing the client, the daemon does not matter.

---

## Vocabulary: where truth lives

Four stores, three different kinds of authority. Getting these labels right is
the difference between a design and a diagram.

| Store | Authority | On loss |
|---|---|---|
| `journal/` | Authoritative logical history — what exists, what it points to, what was deleted | Fatal |
| `blobs/` | Self-verifying immutable payloads — cannot be silently wrong, can be absent, has no opinions | Bounded and legible |
| `index.db` | Materialized view of the journal, plus node-local upload sessions | Rebuild, minus in-flight uploads |
| `staging/` | Transient, non-authoritative | Expected; swept every boot |

The daemon may keep bounded process-local Moka caches for derived work such as
thumbnail bytes and short-lived diagnostic snapshots. These caches are never
read as authority, are safe to discard on restart, and must invalidate or
regenerate when their source cannot be verified. Thumbnail memory is weighted
by encoded bytes; diagnostics have a short TTL and an explicit fresh-scan path.

Two consequences that fall out of this and should drive real decisions:

- **The ignorance is mutual.** The blob store cannot tell you what is live. The
  journal cannot tell you whether bytes are still intact. Only the scrubber,
  reading blobs, knows that. Neither store can audit itself.
- **Loss is asymmetric.** Blob loss is bounded — you know exactly which objects
  are affected, by hash, and can repair them. Journal loss leaves a directory of
  anonymous verified bytes with no names, versions, or delete history. So:
  journal replicates first and eagerly, blobs lazily; journal fsync is never
  batched away for latency, blob fsync may be; on mixed media the journal goes on
  the more reliable device.

## The invariant

> An object is readable **iff** its commit record is durable in the journal
> **AND** every chunk it references is present and verifying in the blob store.

Neither store is "the" truth. Truth is the conjunction.

This is what produces the state that makes the design worth having: journal says
the object exists, blobs are missing or failing verification, therefore the
object is **known-lost** — named, enumerable, reportable, and repairable from a
peer. That state only exists because the two stores are separate and each is
ignorant of the other.

## The delete test

Stop the node, delete `index.db` and everything under `staging/`, restart. You
lose in-flight uploads and nothing else.

Any box in the architecture that does not survive that test and is not labelled
derived or transient is mislabelled.

## Trash and deletion retention

`DELETE /v1/objects/{name}` is a journaled soft delete. The live name is removed
immediately, while its deleted manifest remains owner-scoped and recoverable in
Trash for 30 days. Restore is another journal record and verifies every
referenced chunk before making the version live again. Automatic expiry emits a
permanent-purge record; the explicit “delete forever” action emits the same
kind of record immediately.

Permanent purge removes the historical manifest from the derived index and
leaves any released chunks to the normal tombstone/GC path. Shared
content-addressed chunks are therefore never unlinked merely because one
user’s trash entry was purged. A rebuild reconstructs the exact live/trash
state by replaying object commit, delete, restore, and purge records.

### Overwritten versions

Writing to a name that exists never changes the version that was there: it
becomes an **old version**, which its owner can read, restore or purge for the
same 30 days (`OLD_VERSION_RETENTION`), counted from when it was replaced.
Without that, what an overwrite replaced stayed on disk with nobody able to see
it, count it or remove it.

- **No new record kinds.** Nothing is journaled when a version becomes old:
  which version is live, and when each one stopped being so, follows from the
  commits. Expiry and purging append a single-version `ObjectDelete` carrying
  that time as its deletion time, then an `ObjectPurge`, in one batch. Restoring
  appends an `ObjectCommit` of the same manifest as the next version, after
  verifying its payload, so it can itself be undone. Builds from before this
  feature replay all of it correctly.
- **Derived.** The `old_versions` table is rebuilt from the journal. A delete
  moves only the live version to Trash; the older ones keep their own dates.
- **A quota covers both.** Live files and old versions together stay within an
  account's quota, and the old versions give way, oldest first, once a write has
  been acknowledged. They therefore never cause an upload to be refused, and an
  account without a quota keeps the full 30 days. `usage_bytes` is live files
  only; `old_version_bytes` reports the rest. Trash does not count toward the
  quota.
- **Space comes back later.** Purging releases the references; the chunks then
  wait out the GC grace period, which counts from when the version was replaced.

`GET /v1/versions?name=` lists versions, `GET /v1/objects/{name}?version=N`
reads one, and `POST /v1/versions/restore` and `/purge` act on them.

### Garbage collection

GC excludes chunks referenced by retained manifests or active upload sessions,
regardless of the configured grace period. Loose and packed blobs left by
aborted uploads or crashes are discovered from disk only after their payload
file's last modification is older than the grace cutoff. Candidates remain
transient and are rechecked against all references inside the GC transaction;
no orphan timestamps or reference rows are persisted in the derived index.
An unavailable timestamp conservatively keeps the payload. Collection is
refused when the index is behind the journal, and while the journal has
segments that were set aside (`*.orphan`): they may hold acknowledged history,
and its payloads look unreferenced to an index built without it. Rebuild reconstructs logical
references from the journal before physical candidates can be reclaimed.
The daemon also refuses writer-backed operations against a stale index until
restart replays the durable history. This pre-admission error is distinct from
an index failure after a successful journal commit.

---

## Architecture

```
                              CLIENTS
                PC · mobile · web · CLI · Rust SDK
                                 │
                                 │  HTTPS + bearer token
                                 ▼
╔════════════════════════════════════════════════════════════════════════╗
║  STORAGE NODE        node_id 7f3a…        https://192.168.1.20:7700    ║
╠════════════════════════════════════════════════════════════════════════╣
║                                                                        ║
║  ┌──────────────────────────────────────────────────────────────────┐  ║
║  │ API LAYER                              axum · tokio · rustls     │  ║
║  │ REST · streaming bodies · tokens · limits · health · metrics     │  ║
║  └──────────────────────────────────────────────────────────────────┘  ║
║                                                                        ║
║  ┌───────────────────────────────┐  ┌───────────────────────────────┐  ║
║  │ OBJECT ENGINE        control  │  │ CHUNK ENGINE            data  │  ║
║  │ object ids                    │  │ 4 MiB fixed split             │  ║
║  │ name → object → version       │  │ BLAKE3 per chunk, standalone  │  ║
║  │ manifests · delete markers    │  │ verify on read, always        │  ║
║  │ quota rules                   │  │ range reads                   │  ║
║  │ chunker behind a trait        │  │ ≤ 4 KiB inline, skips here    │  ║
║  └───────────────────────────────┘  └───────────────────────────────┘  ║
║                                                                        ║
║  ┌──────────────────────────────────────────────────────────────────┐  ║
║  │ COMMIT ENGINE                                         control    │  ║
║  │ no bytes pass through — it only orders durability                │  ║
║  │ sessions · idempotency keys · fsync barriers · group commit      │  ║
║  │ journal append · startup replay · orphan recovery                │  ║
║  └──────────────────────────────────────────────────────────────────┘  ║
║                                                                        ║
║  ┌───────────────────────────────┐  ┌───────────────────────────────┐  ║
║  │ JOURNAL                       │  │ BLOB STORE                    │  ║
║  │ authoritative logical         │  │ self-verifying immutable      │  ║
║  │ history — what exists, what   │  │ payloads — cannot be silently │  ║
║  │ it points to, what was gone   │  │ wrong, can be absent,         │  ║
║  │                               │  │ has no opinions               │  ║
║  │ /journal/*.jrn                │  │ /blobs/ab/cd/<blake3>         │  ║
║  │ 64 MiB segments, append-only  │  │ immutable, content-addressed  │  ║
║  │ crc32c framed, LSN by offset  │  │                               │  ║
║  │                               │  │                               │  ║
║  │ loss = fatal                  │  │ loss = bounded and legible    │  ║
║  │ replicate first, eagerly      │  │ replicate lazily              │  ║
║  └───────────────────────────────┘  └───────────────────────────────┘  ║
║                                                                        ║
║  ┌───────────────────────────────┐  ┌───────────────────────────────┐  ║
║  │ INDEX DB                      │  │ STAGING                       │  ║
║  │ materialized view of the      │  │ transient, non-authoritative  │  ║
║  │ journal, plus node-local      │  │                               │  ║
║  │ upload sessions               │  │ /staging/<session>/<seq>      │  ║
║  │                               │  │                               │  ║
║  │ /index.db   sqlite · wal      │  │ a crash may destroy this      │  ║
║  │ last_applied_lsn              │  │ freely — nothing here was     │  ║
║  │ refcounts · tombstones        │  │ ever acknowledged             │  ║
║  │                               │  │                               │  ║
║  │ loss = rebuild, minus         │  │ loss = expected               │  ║
║  │ in-flight uploads             │  │ swept on every boot           │  ║
║  └───────────────────────────────┘  └───────────────────────────────┘  ║
║                                                                        ║
║  ┌──────────────────────────────────────────────────────────────────┐  ║
║  │ BACKGROUND WORKERS                                               │  ║
║  │ scrubber (rate-limited, marks bad blobs, never repairs alone)    │  ║
║  │ GC — tombstone + grace + atomic resurrect · never journaled      │  ║
║  │ orphan staging cleaner · quota monitor · version retention       │  ║
║  │ journal compaction — copy-forward, not truncate                  │  ║
║  │ health reporter                    later: replication · repair   │  ║
║  └──────────────────────────────────────────────────────────────────┘  ║
║                                                                        ║
║  ┌──────────────────────────────────────────────────────────────────┐  ║
║  │ REPLICATION            experimental · journal shipping           │  ║
║  │ retention floor = min(checkpoint, slowest follower ack), 24h min │  ║
║  │ follower past the floor does a full resync                       │  ║
║  │ later: iroh for QUIC · NAT traversal · off-LAN nodes             │  ║
║  └──────────────────────────────────────────────────────────────────┘  ║
║                                                                        ║
║  LOCK   single-instance guard · free-space floor · fs capability probe ║
╚════════════════════════════════════════════════════════════════════════╝
```

**The structural rule this diagram encodes:** the commit engine is a control
plane. No bytes ever pass through it. Bytes go API → chunk engine → staging →
blobs. The commit engine only decides *when* things become durable and visible.
Implementing it as a stream wrapper is the wrong shape and will hurt.

---

## Terminal Operator Console (`lg-tui`)

The TUI is a thin, read-mostly operator client over the daemon API. It does not
open the data directory, duplicate storage logic, or mint credentials locally.
Its production contract is:

- Build one bounded `reqwest` connection pool for the process, with explicit
  connect and request timeouts. Platform certificate validation is enabled by
  default; `--insecure` is an explicit development-only override and
  `--ca-cert` adds a trusted PEM root.
- Fetch health, metrics, and the object list concurrently, but permit only one
  refresh in flight. A slow or offline node must not create an unbounded task
  queue. Host CPU, RAM, and disk statistics are collected in blocking worker
  tasks and are labelled as TUI-host telemetry, never as remote node capacity.
- Keep derived view state, such as case-insensitive object-filter indices, in
  memory and rebuild it only when source data or the filter changes. Rendering
  performs no network or blocking filesystem work and is skipped when state
  is unchanged.
- Maintenance actions call administrator-authenticated daemon endpoints (`/v1/system/pack`,
  `/v1/system/scrub`, `/v1/system/gc`, and `/v1/system/compact`). The daemon
  remains responsible for authorization, follower read-only policy, and all
  durability boundaries.
- Token and P2P panels show commands or operator guidance; they never generate
  fake bearer tokens or fake tickets. P2P tickets are minted on the daemon host,
  require HTTPS, and carry the certificate fingerprint used by the pinned
  Rustls/ring client.
- Terminal raw mode and the alternate screen are managed by an RAII cleanup
  guard so startup failures, interrupts, and runtime errors restore the user's
  terminal.

The TUI is intentionally excluded from the journal and blob-store trust model.
The daemon's journal fsync remains the only write commit point.

### Operator maintenance API

The administrator-only maintenance routes are explicit control-plane operations:

| Route | Effect | Follower policy |
|---|---|---|
| `POST /v1/system/pack` | Pack eligible loose chunks after durable creation and index update. | Reject (`read_only_replica`) |
| `POST /v1/system/scrub` | Verify loose and packed payload CRC/BLAKE3 integrity; read-only. | Allowed |
| `POST /v1/system/gc` | Preview by default; with `"apply": true`, purge Trash and old versions past their 30 days, then reclaim expired tombstones and compact dead pack entries. Uses the server's clock only. A preview changes nothing, so it does not count what the purge would release. | Reject |
| `POST /v1/system/compact` | Copy-forward journal records and reclaim old segments. | Reject |

The response from scrub is a complete report, not a boolean. Clients must
surface authorization failures, follower rejection, and durability errors rather
than treating a failed operation as a successful no-op.

A scrub reads every payload and every closed journal segment. On a large library
that takes days, so it must not hold anything else up. The **survey** takes no
lock and no maintenance hold: it reads through its own connection, paced at the
configured rate, and only notes *suspects*: a payload that failed to verify, or
a referenced chunk that was not where the index said. GC, packing and compaction
may move files underneath it, so a suspect proves nothing yet. The short
**confirmation** then looks at each suspect again under a maintenance hold, where
nothing can move, and only what is still wrong is reported. A report is
therefore never wrong about damage or loss; it may miss what was written after
it began. Each pass starts at a random shard, so a machine that is never on long
enough to finish one still gets all its data read in time.

The background scrub runs weekly at 10 MB/s, counted from the last *completed*
pass, which is kept in `cache/last-scrub.json` across restarts. An operator's
`POST /v1/system/scrub` and `lg scrub` run at full speed. Diagnostics report the
last completed scrub and when it finished; they never start one unless asked for
with `?fresh=1`.

Pack, GC, and compaction answer `409 maintenance_deferred` while a backup or a
scrub confirmation holds maintenance; periodic workers try again a minute later
rather than waiting for their next tick.

## Backups, audit and diagnostics

This layer adds verified directory backups, new-target-only
restore, journal-authoritative security events, bounded rate limiting, and a
shared sanitized diagnostics snapshot. These features do not change the core
authority model:

```mermaid
flowchart TD
    CUTOFF["fsync journal\nand capture cutoff LSN"] --> COPY["Copy authoritative segments\nand immutable payloads"]
    COPY --> HASH["Hash + size verify\nevery bundle file"]
    HASH --> MANIFEST["Sync complete manifest"]
    MANIFEST --> PUBLISH["Atomic publish"]
    PUBLISH --> RESTORE["Verify bundle\ninto empty new target"]
    RESTORE --> REPLAY["Rebuild SQLite\nfrom LSN zero"]
    REPLAY --> SCRUB["Full loose + packed scrub"]
```

The daemon accepts only a single relative backup name under the configured
`--backup-root`; remote callers cannot select an arbitrary filesystem path.
Backup jobs are single-flight. GC, pack removal, and compaction are paused
while a job copies, while reads and ordinary writes remain available. The pause
is enforced by the engine, not by the daemon's job flag: capturing the cutoff
takes a maintenance hold under the engine, and packing, collection, pack
compaction, and journal compaction refuse (`maintenance_deferred`) while any
hold is outstanding. Maintenance therefore either finished before the cutoff or
starts after the bundle is published; it can never move or remove a file the
copy has listed. Before publishing, every captured journal segment must have
been copied at exactly its captured length, and the copied journal must replay
with no damaged frame and end at the cutoff. Restore verification repeats the
replay check against the bundle's own `node_id`.

Every payload is compared with its hash while it is copied, and every chunk that
a retained version needs must be in the bundle. If something is damaged or
missing, the job fails and names the files: a backup that hides a loss is worse
than none, because it replaces the last good one. `--allow-damaged` is the
explicit way to save what can still be read; the manifest then lists the
damage, and verify and restore report it again.

The
bundle contains journal segments through the durable cutoff, payload files,
node identity, and `SALT` when present. It excludes `index.db`, staging, keys,
and plaintext. A temporary bundle without a complete manifest is not a
backup.

The following operator surfaces share the same contracts:

| Surface | Contract |
| --- | --- |
| `POST /v1/system/backups` | Admin-only asynchronous backup start; followers reject it |
| `GET /v1/system/backups/{job_id}` | Admin-only job state and verified publish result |
| `GET /v1/system/diagnostics` | Admin-only sanitized health, integrity, quota, capacity, and recovery snapshot |
| `GET /v1/admin/audit?after=&limit=` | Admin-only keyset audit history, capped at 200 records |
| `lg doctor <DATA_DIR> [--json]` | Local version of the diagnostics snapshot |

Security mutations append a bounded, redacted `SecurityEvent` in the same
journal commit boundary as their state change. Token/session revocation is
immediate in memory and durable for user tokens. Self-disable/delete and
last-enabled-admin disable/delete are rejected before mutation. Login and
admin/password mutation rate limits are process-local, return `429` with
`Retry-After`, and are intentionally not journaled.
Login failures accumulate by normalized username; the limits are in the table
under "One client cannot take the daemon away from the others". Existing
sessions and bearer tokens keep working while a name is on hold.

`/v1/health` remains unauthenticated but exposes only sanitized node health;
passwords, bearer secrets, keys, request bodies, and arbitrary host paths are
never returned by diagnostics or audit.

## The two paths: v0.7 multi-user and media library

The v0.7 web library is a client of the storage engine, not a second storage
system. Accounts, account status, password verifiers, and user-scoped API
tokens are journaled through the existing journaled configuration path.
Browser sessions are node-local and disposable; a restart requires the user to
log in again.

Objects are scoped by a private logical owner prefix (`users/<account-id>/`)
before reaching the existing journal/index path. The prefix is an internal
authorization boundary and is removed from API responses. Blobs remain global
and content-addressed, so identical chunks uploaded by different users are
stored once. Logical user quotas count plaintext bytes in live owner-scoped
names; physical deduplication is reported separately as node telemetry.

The embedded frontend is served from `/app`. It uses account sessions for
the browser and the same owner-scoped `/v1/objects` API used by the Rust SDK
and WebDAV bridge. Photos and videos are views selected by server-side metadata
filters. Photo thumbnails are derived cache files and can be deleted without
affecting replay. Encrypted vaults do not persist plaintext thumbnails. Videos
use verified HTTP range reads and native browser playback; no ffmpeg runtime is
part of the single binary.

### Account onboarding and logical quotas

Administrator-created members are journaled with a random Argon2id-backed
temporary password and `must_change_password=true`. The plaintext onboarding
secret is returned once by the create endpoint and is not retained in the
journal. A first-login browser session can call only the CSRF-protected
`POST /v1/auth/password`; every normal library or administration route rejects
that session until the password change is durably journaled. The same applies
after an administrator resets another account's password over HTTP.
`lg user reset-password` on the daemon host sets a permanent password, so an
operator can recover their own account without a browser.

The Admin dashboard reads derived logical usage and edits the account's
plaintext-byte quota. Upload admission checks the authenticated owner prefix
against that quota, while global content-addressed blobs continue to share
physical storage between accounts. Clearing a quota means unlimited logical
usage; it does not alter or duplicate any blob. The authenticated admin view
also exposes filesystem telemetry for the vault volume (capacity, physical
used, and available bytes) plus aggregate live logical usage across all owner
libraries. This keeps “unlimited” precise: it removes the user's logical cap,
but never promises more physical space than the device has. Member responses
remain owner-scoped and do not expose node-wide capacity or usage telemetry.

Quota admission and the resulting write share the daemon's writer lock.
Replacing a live name credits its current plaintext size (the replaced version
is then trimmed to fit, see "Overwritten versions"); single and bulk
Trash restores check their resulting live usage before journaling. Resumable
uploads count plaintext bytes across all staged chunks, including replacement
of a sequence, and recheck quota and object limits at commit. Commit verifies
staged chunks through the same loose/packed reader used for raw chunk reads.
Direct uploads to bounded accounts require Content-Length and verify that the received body
matches it. A dropped body producer is an error unless it sent an explicit
completion marker, so cancellation cannot commit an incomplete stream.

Idempotency keys are hashed together with the exact owner-scoped object name
in the existing journal metadata field. Rebuild retains that scope. Legacy
unscoped keys resolve only when their recorded object name matches the request.

A write whose record is durable but whose index apply failed answers
`503 index_behind` with `"committed": true` and `durable_through_lsn`, never a
plain failure. Retrying with the same key is the way back: the retry's own
commit catches the index up from the journal before it looks the key up, then
returns the original result. The SDKs therefore send a generated key with every
buffered put and re-send it, a bounded number of times, after `index_behind`,
`index_stale`, or `upload_raced`.

The web layer has two explicitly selectable clients over the same API. The
embedded `/app` client is local Preact with shadcn-inspired CSS primitives; it
is the low-memory, offline-safe fallback embedded in the daemon for Termux,
mobile browsers, and single-binary deployments. PC operators may instead run
the React desktop client from `web/desktop`, built by Vite and served by Bun or
Deno. Bun is preferred on PC; the Deno adapter is intended for Termux and
other hosts where Bun is unavailable. The server proxies `/v1/*` to the daemon
and returns a structured 502 when
the daemon is unavailable. The desktop bundle is not a second authorization or
storage layer: authentication, owner scoping, quotas, filtering, resumable
uploads, and verified reads all remain daemon responsibilities. This keeps the
Termux deployment free of Node, Bun, Vite, Tailwind, CDN, or external-font
runtime dependencies while allowing a richer PC UI.

For a public PC deployment, Cloudflare Tunnel may publish the desktop server
and daemon as separate hostnames, but both origins remain loopback services.
The production Bun/Deno server serves only the built bundle, strips hop-by-hop
headers before proxying, and applies a private no-cache default to API
responses. The daemon applies security headers and private no-store defaults to
API responses, while route-specific derived caches such as photo thumbnails
may opt into a private bounded lifetime. Cloudflare cache bypass rules remain
required for `/v1/*`; the tunnel is a transport boundary, not an authorization
boundary.

Browser session cookies carry `Secure` by default, including when the public
HTTPS origin forwards to a plain HTTP daemon. Operators serving a browser over
plain HTTP on a trusted LAN can opt in with `--allow-insecure-cookies`.

### One client cannot take the daemon away from the others

A client may be slow, paused or hostile. What it holds meanwhile is bounded, and
what everybody needs is never waited for behind it.

| What | Bound |
|---|---|
| Connections | 1024 over HTTP and HTTPS together. 10 s for the TLS handshake, 60 s for the request header. A client that leaves data unread for 15 minutes is dropped. |
| Downloads | 32 verified chunks (128 MiB) in memory over all downloads. A client that stops reading gives its chunk back after 3 s, at once if somebody waits for it, and the chunk is read and verified again when it goes on. Waiting for one takes at most 20 s. |
| Uploads | 64 at a time: 32 for one account, 16 for all Drop links together, 8 for one. Waiting for a slot takes at most 60 s. The next 64 KiB may take a client 120 s, not counting time spent on the disk. |
| Decoding photos | 512 MiB for all of it together, in the order asked for. What an image needs is known from its header, and one that needs more is refused. |
| Sign-ins | Two password checks at a time. Ten failures put a name on hold for five minutes; during a wave of guessing (128 failures a minute) three do for the rest of the minute. A name nobody has guessed at is never put on hold. |

When a wait is over the answer is `503 busy` with `Retry-After`; nothing has
happened to the object and the request can simply be sent again.

A download whose first chunk does not verify is answered with an error. Damage
further in can only end the connection before `Content-Length` is reached; no
byte of a damaged chunk is sent in either case. `Range` is honoured with
`If-Range` only for the exact `ETag`: a resumed download never joins the parts
of two versions.

**Stopping.** `SIGTERM`, `SIGINT` and their Windows counterparts refuse new
connections and let requests in progress finish for up to 30 s. Clients that are
not reading are not waited for. None of this is needed for safety, as a commit
is durable before it is acknowledged; it spares clients a failed request.

### Deployment contract

The checked-in `scripts/bootstrap.sh` and `scripts/bootstrap.ps1` are the
supported one-command deployment path. They default to an authenticated
loopback daemon, create the vault when `journal/` is absent, read or generate
the initial administrator password through stdin, mint a user-scoped token,
and keep the daemon in the foreground. `start-localgarage.sh`,
`start-localgarage.cmd`, and the Makefile delegate to these scripts so the
security and startup behavior stays identical on Linux, macOS, Termux, and
Windows. Secrets are displayed once and are never persisted by the launcher.

The optional desktop process is enabled automatically on non-Android machines
when Bun or Deno is installed, with Bun preferred. Termux uses `/app` by
default, while `LG_DESKTOP=1` can run the React bundle through Deno when Bun is
unavailable. `make serve` is deliberately a supervisor-friendly existing-vault
path: it does not initialize storage, mint credentials, or start a second
frontend process. Vault deletion is never part of `make clean`; it requires
the explicit `make purge-data CONFIRM=DELETE` guard. `BACKUP_ROOT` is passed
through the Makefile and platform bootstrap scripts to `lg serve --backup-root`;
when omitted, verified backup bundles are stored under `<DATA_DIR>/backups`.
The Makefile also exposes `doctor`, `backup-verify`, `restore`, `crash-test`,
and `soak-test` wrappers for the operational workflows.

```
WRITE                                            touches
  POST /v1/objects
  → session opened                               index.db  (session row)
  → stream · split 4 MiB · BLAKE3                chunk engine
  → chunks fsynced                               staging/
  → linked into place                            blobs/
  ══ journal append + fsync ═══════════ COMMIT POINT ══════════
  → 200 OK to client
  → index applied, batched, LSN-tracked          index.db

READ
  GET /v1/objects/{id}
  → resolve name → object → version              index.db
  → manifest → chunk list                        index.db
  → read chunks, verify BLAKE3, stream           blobs/
  never touches the commit engine or the journal
```

Crash **above** the commit point leaves only garbage — orphan staging
directories and unreferenced blobs, both GC-reclaimable, with no client having
been told anything succeeded. Crash **below** it means the index is merely behind
the journal, which replay from `last_applied_lsn` repairs on the next boot.

Because blobs are content-addressed, a torn blob write is self-detecting — the
bytes will not hash to their filename. Blob writes therefore need atomic rename
for tidiness, not for correctness. This meaningfully shrinks Windows exposure,
where the journal append is covered cleanly by `FlushFileBuffers` with no
directory fsync required.

### Formal Commit Barrier Ordering

Every write path strictly executes in this deterministic order:

| Step | Operation | Target | Platform Barrier Semantics |
|---|---|---|---|
| **1** | Stage chunk payload | `staging/<session>/<seq>` | Temp file write |
| **2** | Sync staged chunk | `staging/<session>/<seq>` | POSIX `fsync` / Windows `FlushFileBuffers` |
| **3** | Atomic link / rename | `blobs/ab/cd/<hash>` | Atomic filesystem rename / hard-link |
| **4** | Directory sync | `blobs/ab/cd` | POSIX directory `fsync` (Linux/macOS; N/A on Windows) |
| **5** | Journal append | `journal/<seq>.jrn` | Append CRC32C framed `ObjectCommit` record |
| **6** | **Journal Fsync (Commit Point)** | `journal/<seq>.jrn` | POSIX `fsync` / Windows `FlushFileBuffers` |
| **7** | Client Acknowledgment | HTTP `200 OK` / `201 Created` | Returns `Committed` metadata to client |
| **8** | Index materialization | `index.db` | Applied inside SQLite WAL transaction with `last_applied_lsn` |

Steps 1–4 run **without the engine**. An upload takes the engine only to
admit itself (open a session, check free space and quota) and again for steps
5–8. Between them a stager reads the client's bytes, hashes and stores each
chunk on its own, so a slow or stalled client delays nobody else's writes.
This is invariant 7 taken literally: no bytes pass through the commit engine.

Staging outside the engine needs three rules, because until a durable
manifest or a session chunk row references a chunk, nothing in the index
protects it:

1. **Pin before checking residency.** Each chunk's hash is pinned in a
   process-local table before the stager decides whether a verified copy
   (loose or packed) already exists. Pins are never persisted; after a crash
   nothing was acknowledged and staged chunks are ordinary aged orphans.
2. **Collection never removes a pinned chunk**, and checks the pin table while
   holding the same lock it unlinks under, so a stager either sees the chunk
   gone and stores it again or pinned it first.
3. **Commit re-checks residency under the engine.** Every chunk the manifest
   names must still be present, loose or in an indexed pack, before step 5.
   This closes the window in which a collection decided before a pin was
   taken but committed after. A failed check refuses the commit
   (`upload_raced`, retryable) and appends nothing.

Quota and retry-token admission are checked at admission and again at commit,
against the bytes actually staged. An upload body that delivers nothing for
120 seconds is abandoned.

A chunk whose verified copy is already resident is not written again: its
address is computed from the in-memory bytes first, so a deduplicated chunk
costs no staging write and no fsync.

### Group commit

Concurrent commits share one journal fsync; the commit point does not move.
The daemon's write paths (object PUT, upload-session commit, delete, Drop
upload) hand their commit step to a group committer. A committer queues its
commit and either waits or, when no batch is running, leads one:

1. Take the commits queued at that moment (at most 64), and the engine.
2. `begin_group`: catch the index up if needed, then open one SQLite write
   transaction (`BEGIN IMMEDIATE`) that the whole batch shares.
3. Run each commit through the ordinary engine methods. Inside a group, each
   one appends its records without a sync and applies them in a savepoint of
   the shared transaction, so later commits see earlier ones (version
   numbers, idempotency keys, quota usage) while no reader sees any of them.
   A commit that fails before journaling keeps its own error and does not
   affect the rest.
4. `finish_group`: one journal fsync, **the commit point for every record in
   the batch**, then commit the index transaction.
5. Only then settle each commit's result. The leader's own commit is in the
   first batch; whatever queued meanwhile is led by another thread, so that no
   client waits for the commits of others that came later.

Failure handling follows from where the commit point is:

- **The fsync fails.** The index transaction is rolled back and every commit
  that journaled is told it failed (`journal_unusable`); the writer refuses
  all work until reopen, where replay keeps or truncates the unsynced tail.
- **The index commit fails after the fsync.** Every record is history, so
  every commit that journaled gets `index_behind` (durable, not yet visible),
  and the next write catches the index up from the journal.
- **One commit's apply fails inside the group.** Its record is already
  appended and goes down with the group's fsync, so it reports
  `index_behind`. Later commits in the batch find the index stale and are
  refused before appending (`index_stale`); nothing is applied past it.
- **A commit panics.** It is reported as `engine_unusable`; whatever it
  appended is whole and is synced with the group, which replay permits for
  any unacknowledged write. The batch carries on.

Maintenance and checkpoints refuse to run inside a group (`InsideGroup`), and
a group never outlives the engine lock its leader holds. Crash cases kill the
process before the shared fsync, between it and the index commit, after the
index commit, and at journal, index and blob boundaries inside a group.

---

## Journal format

### Segments

```
/journal/
├── 0000000000000001.jrn      first_lsn encoded in the name
├── 0000000000004096.jrn
└── 0000000000008192.jrn      ← open for append
```

Roll at 64 MiB or 1 hour, whichever comes first. Each segment opens with a header
so a segment is self-describing if it is ever copied off the machine alone.

```rust
struct SegmentHeader {
    magic: [u8; 8],        // b"LGJRNL01"
    format_version: u16,
    node_id: [u8; 16],
    first_lsn: u64,
    created_at_unix_ms: u64,
}
```

### Frame

```
┌────────┬────────┬──────┬──────┬──────────────────────┐
│ len u32│crc32c  │kind  │flags │ payload (postcard)   │
│        │  u32   │ u8   │ u8   │                      │
└────────┴────────┴──────┴──────┴──────────────────────┘
   crc32c covers kind + flags + payload
```

`len` caps at 1 MiB; larger is rejected at append time.

**LSN is not stored in the frame.** It is implied by position:
`first_lsn + record_ordinal`. One less thing that can disagree with itself.

**Kind numbering carries forward compatibility.** `0..=127` are critical — an
unknown one aborts replay with a clear error. `128..=255` are optional — an
unknown one is skipped. One convention now, one avoided format break later.

**Record layouts are append-only.** Postcard is not self-describing, so a field
added to a record cannot be read back by `#[serde(default)]` from a payload
written before it existed. A new field may only be appended, and the decoder
reads every layout ever written: `ObjectCommit` is decoded as its first-release
layout followed by an optional `crypto_scheme` byte, absent meaning plaintext
(scheme 0). A byte-level fixture of the first-release layout is kept in the
tests and replayed through a real journal, including after an index rebuild.

### Record kinds

| Kind | Name | Purpose |
|---|---|---|
| 1 | `ObjectCommit` | An object version exists. The only record that creates data. |
| 2 | `ObjectDelete` | Tombstone for an object version, or the whole object. |
| 3 | `ConfigSet` | Quotas, tokens, retention policy — journaled so rebuild restores them. |
| 4 | `Checkpoint` | Index is materialized through this LSN. Enables retention. |
| 5 | `QuotaUsage` | Durable committed Drop-quota delta; replay rebuilds usage. |
| 128 | `Annotation` | Free-form operator notes, safely ignorable. |

```rust
struct ObjectCommit {
    object_id: [u8; 16],
    name: String,
    version: u64,
    size: u64,
    content_hash: [u8; 32],       // BLAKE3 of the whole object
    body: Body,
    user_meta: Vec<(String, String)>,
    created_at_unix_ms: u64,
}

enum Body {
    Inline(Vec<u8>),                        // <= 4 KiB
    Chunked(Vec<(/*hash*/ [u8; 32], /*len*/ u32)>),
}
```

Chunk offsets are implied by order and length. Storing them invites a manifest
whose offsets disagree with its lengths.

### GC does not journal

Deleting a blob is physical reclamation, not a logical state transition, and
refcounts are derivable from `ObjectCommit` and `ObjectDelete` history. The
tombstone table and pending-delete grace timers therefore live entirely in the
index as derived, node-local state.

A crash mid-GC needs no replay: blobs are content-addressed, so a half-finished
sweep leaves either a valid blob or an absent one, both of which the next pass
handles. This keeps the journal purely logical, which is what makes shipping it
to another node meaningful.

---

## Replay

Run on **every** boot, not only after a crash. Running it unconditionally is what
keeps the recovery path from rotting.

```
open LOCK
read index.last_applied_lsn        (0 if index absent → full rebuild)
for each segment with last_lsn >= last_applied_lsn:
    verify header, node_id, format_version
    for each frame:
        len implausible, or short read, or crc mismatch
            in the tail segment, at or after last_applied_lsn + 1
                → keep a copy of the cut bytes, truncate the segment at the
                  last good offset, stop replay entirely
            in the tail segment below that, or in any closed segment
                → refuse to open; change nothing on disk
        lsn <= last_applied_lsn → skip
        unknown optional kind → advance last_applied_lsn only
        apply to index in a transaction, with last_applied_lsn set
          in the same transaction
index cursor beyond the recovered journal → refuse to open
drop staging dirs with no session row
drop session rows older than TTL
```

Rules that matter more than they look:

1. **Stop at the first bad frame and never scan past it.** Some devices retire
   sectors out of order, so a valid-looking record can sit beyond a torn one.
   Reading it would resurrect state that was never acknowledged.
2. **Truncate the file on reopen, not just in memory.** Otherwise the next append
   writes past the garbage and permanently embeds it.
3. **Apply and advance `last_applied_lsn` in the same index transaction.** That
   is what makes replay idempotent.
4. **Only the tail can be torn.** The writer syncs a segment before creating
   its successor, so a closed segment never holds an unsynced append. Damage
   there is media corruption or tampering, and every later segment holds
   acknowledged history; truncating would silently discard it. Replay refuses
   with the damaged path and offset and leaves the evidence untouched.
   Keeping the valid prefix anyway is an explicit operator decision:
   `lg rebuild-index --salvage-journal`, which sets later segments aside as
   `*.orphan` rather than deleting them.
5. **The index is the witness to what was acknowledged.** It only applies
   records after their journal sync, so:
   - damage in the *tail* segment below the index cursor is rot, not a torn
     append. Replay refuses before it cuts anything;
   - a cursor beyond the recovered journal means synced records vanished.
     Opening anyway would reuse those LSNs, so the engine refuses;
   - `rebuild-index` checks the journal against the old index before removing
     it, and refuses on either. `--salvage-journal` is the explicit way to go
     on without the missing history.
6. **Recovery keeps every byte it cuts.** A torn tail is copied beside the
   journal as `*.torn` (the newest 8 are kept) before the segment is cut. If
   an intact record is found in the cut bytes, or whole segments are set
   aside, they may be acknowledged history and are kept as `*.orphan`.
7. **A writer that saw an I/O error stops.** After a failed append, roll, or
   fsync the on-disk tail is unknown, and after a failed fsync the kernel may
   report a later one as successful for pages it dropped. Every later append
   and sync is refused (`journal_unusable`) until reopen, where replay repairs
   the tail.
8. **The cursor moves one record at a time.** The index applies only the
   record right after its cursor; a later one is refused (`IndexGap`), because
   moving the cursor past an unmaterialized record would hide it from every
   later replay. Only an index that has applied nothing starts wherever the
   retained journal starts.
9. **A failed apply is caught up, not waited out.** An index apply can fail
   after the journal fsync: the record is history and the cursor stays behind
   it. Before the next write, admission, or maintenance step, the engine
   replays the records the index lacks from the journal, the same way opening
   does. Nothing is appended behind a stale index; if the catch-up fails too,
   the operation is refused (`index_stale`) and nothing is committed.
10. **An index older than the journal is rebuilt.** If the index cursor is
    older than the first record the journal still holds, the records it lacks
    were compacted away and replay cannot catch it up. Opening rebuilds the
    index from the journal and reports it. Checkpoints (below) make this
    unreachable unless the device ignored a flush or an old `index.db` was put
    back by hand.

`rebuild-index` is the same code path with `last_applied_lsn = 0`. It is allowed
to drop in-flight sessions and then sweep their staging directories — nothing was
acknowledged, so nothing is lost. This must be a decision, not an accident: the
index is a materialized view **plus** node-local session state, and only the
first half is reconstructible.

---

## Compaction and retention

Compaction is **copy-forward, not truncation**: read the oldest segments,
re-append records still live per the index, then drop the originals. Truncation
alone would suffice if the journal held only pointers, but it holds inline
bodies, so live records have to move.

Copy-forward changes journal order: copies land *after* records in segments
that were not compacted. Four rules keep the live index and a rebuild from the
compacted journal identical:

1. **Version order, not LSN order, defines "newest".** A name's head is its
   highest live version, and the next version number follows the highest
   version recorded for the name. An object version's `lsn` says where its
   commit currently sits in the journal and nothing more.
2. **A copied version carries its state, not its history.** Compaction
   re-appends each retained `ObjectCommit` and, when that version is in Trash,
   an explicit single-version `ObjectDelete` with the original deletion time.
   `ObjectDelete`, `ObjectRestore` and `ObjectPurge` are never copied verbatim.
   A whole-object delete copied to the tail would also tombstone every version
   committed after it.
3. **Only a prefix is compacted.** A pass compacts an unbroken run of the
   oldest closed segments and stops at the first one it must keep: too new,
   above the retention floor, or unreadable. Rule 2 depends on this, because
   every commit a dropped delete, restore or purge refers to must be in the
   same run or an earlier one. Segment age alone is not enough, since the clock
   can step backwards.
4. **Compaction never judges liveness from a stale index.** A commit whose
   index apply failed after the journal fsync is durable but invisible there.
   Compaction first replays it from the journal (replay rule 8) and refuses if
   it cannot.

**Only history worth dropping is rewritten.** Everything live in a compacted
segment is written again, so compacting a journal that is all live costs its
whole size and gains nothing, every time. Periodic compaction takes the longest
run of oldest segments of which at least a quarter of the records is dead. The
live ones are counted in the index, by LSN, without reading a segment; records
with no LSN there (configuration, audit events, quota usage) count as live. It
takes one segment at a time and lets go of the engine in between. `lg compact`
compacts whatever the other limits allow.

No record format changes: the explicit delete is an ordinary `ObjectDelete`.
Journals compacted by v0.7.2 and earlier may already hold copies ordered after
the deletes that should hide them. Rule 1 corrects their heads on rebuild, but a
copied commit that already follows its delete reappears on rebuild and has to
be deleted again.

Retention floor is `min(checkpoint_lsn, oldest_follower_ack_lsn)` with a hard
minimum of 24 hours or 1 GiB, whichever is larger. A follower that falls behind
the floor does a full resync rather than an incremental catch-up.

**A checkpoint makes the index durable before history is dropped.** The index
runs at `synchronous = NORMAL`, so a power loss can roll it back to an earlier
cursor, and replay can only redo the lost transactions from records the journal
still holds. A checkpoint commits one index transaction at `synchronous = FULL`,
which syncs the WAL and every transaction before it, then journals
`Checkpoint { up_to_lsn }` with the cursor it reached. Every compaction pass
checkpoints before it chooses segments, so every record in a dropped segment is
at or below a durable cursor. An idle node appends no new checkpoint. The same
barrier runs before pack compaction removes a pack: the index has just moved
that pack's entries, and a rolled-back index must not point into a removed
file.

A follower acknowledges by asking: a request for records from LSN `n` means it
holds everything before `n`. The primary keeps the latest position per
replication credential (and per synchronous follower) in memory, and periodic
compaction keeps the segment holding the slowest position and everything after
it, never less than the newest 24 hours and the newest 1 GiB of journal. A
position not refreshed for 7 days stops holding history back, so a
decommissioned follower cannot pin the journal forever. Positions are not
persisted: after a primary restart only the 24 h / 1 GiB minimum protects a
follower until it next polls. A manual compaction may pass an explicit floor,
which overrides the computed one.

**Fix these constants before v0.1 ships.** Once a second node exists, changing
them changes the replication protocol.

---

## Locked decisions

| Decision | Locked as | Why |
|---|---|---|
| Truth | Journal + blobs. `index.db` is derived and disposable. | Makes DB corruption a rebuild; makes replication a log-shipping problem |
| Commit point | Journal fsync. Nothing else acknowledges. | One sequential append + fsync beats a `synchronous=FULL` SQLite commit |
| Index engine | SQLite, WAL, `synchronous=NORMAL`, one writer + read pool | Index is derived from journal, so crash recovery replays from last_applied_lsn. Normal fsyncs WAL on checkpoint. |
| Chunking | 4 MiB fixed, standalone BLAKE3 per chunk, chunker behind a trait | See below |
| Inline threshold | 4 KiB, not 64 KiB | See below |
| Group commit | Yes, from the start | ~50 lines, no correctness cost, 10x on concurrent small writes; retrofitting means churning the one path you least want to touch |
| Sessions | Node-local, never journaled | In-flight upload state belongs to one machine and must not replicate |
| Deletes | Grace-period tombstones with atomic resurrection | GC never unlinks in the same transaction that drops a reference |
| Durability | Platform trait from commit one | Unix fsync-and-rename; Windows `FlushFileBuffers` + `MOVEFILE_WRITE_THROUGH` |
| Identity | `node_id` in the journal record format from migration one | Free now, expensive later |
| Client | SDK, CLI, WebDAV, and the web clients share the daemon API | No S3 compatibility |
| Resumable uploads | Sessions of numbered chunks, committed as one object | Chunks arrive in parallel and in any order, and one that is sent again replaces itself. Was planned as tus-style, which appends to one offset |

### Why standalone chunk hashes, not BLAKE3 subtree hashes

Aligning chunk boundaries to the BLAKE3 tree so a chunk hash is an interior node
of the object hash tree does not work here. BLAKE3 mixes a chunk counter into
leaf compression, so a subtree chaining value depends on its byte offset within
the object — identical bytes at different offsets hash differently, and a subtree
CV is not the same value as hashing those bytes standalone.

The choice is therefore: offset-dependent subtree hashes (elegant verification,
no dedup) **or** standalone per-chunk BLAKE3 (dedup, content-addressed store,
trivial scrub). We take the second. Verification granularity is one chunk, which
is fine — a range read fetches the covering chunks, verifies them, serves the
slice.

**No bao / bao-tree in v1.**

### Why the inline threshold is 4 KiB

Inline bodies live in the journal, and compaction is copy-forward, so every live
inline byte is rewritten on every compaction pass. At 64 KiB, ten million small
objects means 640 GB of journal getting rewritten periodically. At 4 KiB it is
40 GB, and 4 KiB still captures the case where inlining actually pays —
sub-block objects where a whole filesystem block and inode would be wasted on a
500-byte payload.

If small-object workloads turn out to dominate in practice, the graduation path
is pack blobs (the restic model: many small objects appended into one
content-addressed 64 MiB pack, manifest points at pack hash plus offset).
**Do not build that in v1.**

---

## Platform durability

A `Durability` trait, implemented per platform, from the first commit.

| | Unix | Windows |
|---|---|---|
| File flush | `fsync` | `FlushFileBuffers` |
| Directory flush | `fsync` on parent dir | **Does not exist** — rely on NTFS metadata journaling |
| Atomic replace | `rename` | `MoveFileExW(MOVEFILE_REPLACE_EXISTING \| MOVEFILE_WRITE_THROUGH)` |

Syncing a directory makes the entries *in* it durable, not the directory's own
entry in its parent. Every durable directory the engine creates (the pack
directory, the data directory and its layout at `init`, backup bundle trees) is
created through `Durability::create_dir_all`, which flushes each newly created
directory into its parent before returning. The blob fan-out is created under a
lock per first byte of the hash, so no writer can use a directory that another
one has created but not flushed yet.

**What is found on disk is not known to be durable.** A process can be killed
between a write and its flush; the page cache keeps the bytes, so the next
process reads them back as if nothing had happened, and a power cut can still
take them away. Anything about to be relied on is therefore flushed by whoever
finds it:

- on open, the journal tail and its directory, before a record is applied to the
  index; the data directory and `blobs/`; and every pack the index does not know;
- the first time a process uses `blobs/ab`, that directory and `blobs/` itself;
- on every deduplicated write, the directory holding the existing blob.

The harness has two halves. Failpoints kill a real process, which finds errors in
the order of operations but none in flushing. `lg-testkit`'s `power` module
records what was actually flushed and, at every flush, builds the disk a power
cut would leave: only what was flushed, or that plus a random part of the rest,
with the index current, rolled back or gone. Leaving out any one kind of flush
fails the suite.

`init` writes `SALT` and then `node_id`, each to a temporary file that is flushed
and renamed into place, with the directory flushed after each. `node_id` marks a
finished init: a crash before it leaves a directory `init` accepts again, and no
crash leaves `node_id` without a whole `SALT`, which would otherwise make key
derivation fall back silently to the legacy global salt. The crash harness kills
`init` at both boundaries.

Windows-specific landmines:

- **`MAX_PATH` 260** unless long paths are enabled. Use `\\?\`-prefixed paths.
- **Antivirus transiently locks freshly written files.** Renames *will*
  intermittently fail with `ERROR_SHARING_VIOLATION`. Bounded retry with backoff,
  and document an exclusion recommendation.

Filesystem capability probe at `init`:

- **Refuse** SMB/NFS-mounted data directories. The daemon must own local storage.
  Linux reads the `statfs` magic number (NFS, SMB, CIFS, SMB2, Ceph, AFS, NCP),
  macOS the `MNT_LOCAL` flag, Windows `GetDriveTypeW` (`DRIVE_REMOTE`, which
  covers mapped drives and UNC shares). There is no override.
- **Refuse** FAT32/exFAT (non-atomic rename-over-existing, no hardlinks) —
  common on Pi SD cards and cheap NAS boxes — unless the operator accepts the
  risk with `lg init --allow-unsafe-filesystem`.
- Anything the probe does not recognise (FUSE, 9p, Android `sdcardfs`, an
  unlisted type, a platform without a probe) is accepted and reported, never
  refused: a wrong refusal would leave an operator with no way to start.
- The probe runs before `init` creates anything, on the nearest existing
  ancestor of the data directory. Opening an existing data directory never
  refuses; `serve` logs the filesystem's limitations on every start, and
  diagnostics (`lg doctor`, `GET /v1/system/diagnostics`) report
  `filesystem_type`, `filesystem_class` (`local`, `network`, `fat`, `unknown`),
  and `filesystem_warnings`.
- Use lowercase hex consistently; the data directory may be case-insensitive.

---

## Known risks, ranked

1. **Single disk, no redundancy.** We detect rot; we cannot fix it. This must be
   stated in the README, in `--help`, and in the health endpoint. Overpromising
   here is the fastest way to lose credibility.
2. **The GC/delete path.** Historically the top source of catastrophic bugs in
   every content-addressed store ever built. The specific race: uploader sees
   chunk X already exists and skips writing it; GC deletes X; uploader commits a
   manifest pointing at a deleted chunk. Mitigation is the grace-period plus
   atomic-resurrect rule, and previewing as the default for every
   operator-started collection: `lg gc`, `POST /v1/system/gc` and the TUI
   report what they would remove, from the collection's own selection rolled
   back, until told to apply. The daemon's hourly background collection still
   applies, with the 30-day grace period.
3. **fsync lies.** Consumer SSDs, USB-SATA bridges, SD cards, some NAS firmware.
   Unfixable; probe and report, and never claim durability we do not have.
4. **ENOSPC mid-write.** Free-space floor of `max(1 GiB, 2% of volume)`. Running
   a filesystem to zero is a classic corruption trigger and SQLite needs headroom
   to commit.
5. **Two daemons, one directory.** Mandatory lockfile, day one.
6. **Wall-clock skew** driving TTLs and version ordering. Monotonic commit
   counter for ordering; wall clock only for display and retention policy.
7. **Silent partial reads.** Never stream unverified bytes and discover the
   problem at the end. When a chunk fails verification, return an error — never
   the corrupt bytes.

---

## Roadmap

What is left for 1.0 and what comes after is in
[docs/PRODUCTION_HARDENING_PLAN.md](docs/PRODUCTION_HARDENING_PLAN.md). This is
how the project got here.

**v0.1 — trustworthy single node.** `init` / `serve` / `status` / `scrub` /
`rebuild-index` / `gc`. One volume, one tenant, bearer tokens hashed at
rest, TLS with a generated CA plus fingerprint pinning. PUT (streaming) / GET
(ranged) / HEAD / DELETE / LIST (prefix + cursor). Resumable uploads. Versioning
and retention. Quotas, free-space floor, scrubber, health, metrics. Rust SDK and
CLI. Single binary, with definitions for systemd, launchd and the Windows task
scheduler (`lg service generate`).
**And the crash-injection harness.**

**v0.2 — second node.** LAN discovery, journal shipping, chunk pull by hash,
repair from peer. Async replication to a follower — not consensus. Reads from
either node, writes to primary, manual failover.

**v0.3 — advanced cluster & durability primitives.**
- Synchronous 2-node replication before ACK (`--sync-replication-to`).
- Small blob packing (`.pack` files) to eliminate inode exhaustion.
- P2P WAN replication with portable tickets (`lg p2p ticket` & `lg-ticket://`).
- WAN connectivity diagnostics via UPnP discovery and STUN. Automatic IGD
  port mapping remains planned and must not report success until an
  `AddPortMapping` request has completed and the TCP endpoint is verified.
- Rich interactive Terminal UI dashboard (`lg-tui`).
- Encryption of file contents at rest (ChaCha20-Poly1305 AEAD + Argon2id KDF).

**v0.6 — operator and production hardening.** The storage hardening pass is
implemented and verified, including strict contiguous replication, packed-blob
scrubbing and repair, durable Drop quota usage, bounded encrypted sessions,
platform durability diagnostics, and the production-safe `lg-tui` operator
console described above.

**v0.7.2 — trust and operations hardening plus safe deletion workflows.** Verified online directory backups,
new-target restore, journaled security audit events, automatic
credential/session revocation, bounded mutation rate limits, sanitized
diagnostics, low-cardinality operations metrics, and the extended deterministic
crash/restart harness are implemented without adding a runtime dependency.

**v0.4+ — native OS integration.**
- Native OS Mount via Embedded WebDAV Loopback Bridge (`lg mount Z:` / macOS / Linux).
- Web Dashboard / Lightweight Admin Web UI.

WebDAV remains a scoped client protocol. S3 compatibility is intentionally
excluded from the product boundary.

**Explicitly not on the roadmap:** Raft. For object storage you need consistent
*placement*, not a consistent *log*, and hash-based placement plus anti-entropy
gets you very far. Garage chose CRDTs over consensus for exactly the unreliable,
heterogeneous links this project targets.

---

## Constants to fix before v0.1

| Constant | Proposed | Changing it later costs |
|---|---|---|
| Chunk size | 4 MiB | Re-chunking every object |
| Inline threshold | 4 KiB | Journal rewrite |
| Segment size | 64 MiB | Retention math |
| Segment roll interval | 1 hour | Retention math |
| Retention floor | max(24h, 1 GiB) | **The replication protocol** |
| Follower position expiry | 7 days | How long an offline follower can rejoin incrementally before it needs a full resync |
| GC grace period | > max upload duration; ships at 30 days, the Trash retention (`gc_grace` defaults to `TRASH_RETENTION`) | Correctness of the resurrect rule |
| Chunks per object | 27,900 (about 109 GiB at 4 MiB) | Nothing to lower; raising it means a larger `MAX_RECORD_LEN`, which older builds refuse to read |
| Session TTL | 24 h | Client resume expectations |
| Free-space floor | max(1 GiB, 2%) | Nothing; safe to tune |
| Scrub rate | 10 MB/s, weekly | Nothing; safe to tune (`--scrub-rate`, `--scrub-interval-hours`) |

---

## Subsystems and Active Implementations

### 1. Encryption of File Contents at Rest
- **Scheme**: ChaCha20-Poly1305 with Argon2id passphrase key derivation.
- **Per-Vault Unique Salt**: Generated as 16 random bytes during `lg init` and stored in `<data_root>/SALT`.
- **Convergent Encryption**: Nonces are deterministically derived from `BLAKE3_keyed(master_key, plaintext)[..12]`. This preserves cross-object deduplication for identical plaintext chunks under the same master key without leaking content to blind replica nodes.
- **Security Considerations**:
  - *Confirmation-of-File*: Any party who has read access to the encrypted blob store and already possesses candidate plaintext can verify whether that plaintext exists in the vault. This is an inherent property of all content-addressed convergent encryption schemes (restic, Tahoe-LAFS) and is the explicit trade-off for deduplication.
  - *What is not hidden*: names, sizes, times, accounts, and the BLAKE3 hash of every object's plaintext are in the journal in the clear. Whoever can read the vault can tell whether it holds a file they already have. File contents are hidden.
  - *Record Scheme Flag*: Object commit records carry `crypto_scheme: 1`, enabling exact manifest length checks and distinct `Error::WrongKey` authentication reporting.
- **Key check**: the first time a vault is given a key, a keyed check value of it is committed to the journal. From then on a start with another key or with none is refused, and every upload checks it again under the writer lock. A mistyped passphrase used to be accepted and made new files unreadable with the right one. A vault encrypted before this existed has no check value; its key must decrypt a stored object first.

### 2. Self-Describing Small-Blob Packfiles (`blobs/packs/`)
- **Layout**: `[4-byte magic b"LPK1"][32-byte BLAKE3][4-byte u32 LE len][N bytes payload][4-byte CRC32C]`.
- **The Delete Test**: Deleting `index.db` triggers a full startup scan (`scan_pack_dir`), validating all pack magic and CRC32C footers, seamlessly restoring SQLite `pack_entries` from self-describing on-disk containers. Packs the index already knows are not rescanned at boot: a pack is indexed in one transaction after it is durable, so only unknown packs (fresh index, or a crash between writing and indexing) are read.
- **Damage does not end a scan**: every entry is self-verifying (CRC32C over the frame, BLAKE3 over the payload against its address), so a scan records a damaged region and resumes at the next entry that verifies. Intact entries after damage stay reachable; a resynchronized entry can never be served under the wrong hash. Recovered locations never displace an existing index entry for the same hash.
- **Relocation**: packing and pack compaction move immutable chunks. A detached read plan whose recorded location is gone re-resolves the chunk through the index and verifies it again; a copy that exists but fails verification is reported, never bypassed.
- **Compaction & GC**: Unreferenced packed blobs are dropped from `pack_entries` during GC, and `compact_packs()` rewrites sparsely populated packs into fresh containers, permanently erasing deleted data from disk.

### 3. WebDAV Virtual Filesystem & Native OS Mount
- **Loopback Bridge**: Embedded HTTP/1.1 WebDAV server mapping `lg-sdk::VirtualFileSystem` to native OS drive letters (`lg mount Z:`).
- **Mount credentials**: Each bridge has a random password scoped to its
  lifetime and checks the listener authority before accepting Basic or Digest
  authentication. The Windows client passes the password directly to the network
  provider. Manual clients enter it at their WebDAV credential prompt.
- **Range Reads**: `Range` and `If-Range` are passed on to the daemon as the client sent them, and bytes stream through as the daemon verifies them, never buffered as a whole. Status, `Content-Range` and `ETag` come from the daemon's live response rather than the cached listing. Ranges used to be cut to 16 MiB, which made clients that resume a download keep only a part of it.
- **MOVE and COPY**: Files and whole folders, with `Overwrite` honoured (`F` and an existing destination is `412`; a replaced destination is `204`, a new one `201`). Folders are name prefixes, so a transfer copies object by object and is not atomic: a failure leaves every source in place, and a MOVE removes its sources only after every copy committed. With `Overwrite: T` objects at the destination that the transfer did not write are removed after the copy, reaching the state RFC 4918 describes without deleting the destination before the copy is known to have succeeded. A transfer onto a folder that contains its own source is refused (`403`): replacing that folder would remove the source's neighbours.
- **DELETE of a folder** moves everything below it to Trash, object by object.
- **Timestamps**: `getlastmodified` (RFC 7231 date) and `creationdate` (RFC 3339) are the version's commit time; folders, which exist only as prefixes, report the listing time.
- **Windows WebClient Registry Notice**: WebDAV on Windows defaults to 50 MB; `lg mount` automatically inspects `FileSizeLimitInBytes` and guides operators to configure 4 GB limits.

### 4. Blind Follower Replication & Self-Healing
- **Log Shipping**: Follower pulls journal records from primary LSN, writes to local journal, links raw chunks into `blobs/`, and applies records to local index in the identical deterministic order.
- **Blind Replication**: Followers replicate, verify BLAKE3 hashes, and store encrypted blobs without ever needing the vault master key or passphrase.

### 5. Ephemeral Drop Tokens & Upload Confinement
- **Scoped Drop Tokens**: Mobile browser uploads authenticate via ephemeral capability tokens (`drp_<16 hex bytes>`).
- **Path Confinement**: Uploads are strictly confined to the token's configured prefix; all names undergo path traversal validation (`..`, control characters, backslashes, absolute paths). The prefix is normalised when the token is minted (surrounding slashes dropped; no backslash, control character, or empty, `.` or `..` segment; `400 invalid_drop_prefix` otherwise).
- **Account Libraries**: Every account's library lives under `users/<account id>/`. A Drop name chosen by the uploader may never land there (`400 drop_name_reserved`), so a link with an empty or ordinary prefix cannot write into any account. Only an administrator can point a link into an account, by minting it with a prefix inside `users/<id>/` for an account that exists; uploads through it are admitted and rechecked at commit against that account's quota, need a `Content-Length` when the account is bounded, and stop when the account is disabled or deleted (`403 drop_target_unavailable`).
- **Atomic Quota Reservation**: Active Drop requests reserve capacity separately from committed journal usage in `TokenStore`. Failure or cancellation releases only the capacity that request reserved. The engine also checks cumulative durable usage under the writer lock before the object/quota journal commit; completion reconciliation never lowers committed usage.
- **Time Bounds**: Expired drop tokens are rejected at the edge before allocating any storage resources.

### 6. P2P Replication & Capability Ticket Security
- **Topology & Capability Model**: P2P pairing between daemons is established via base64-encoded `P2pTicket` tokens (`lg-ticket://<b64>`) minted by a primary node.
- **HTTPS and TLS Fingerprint Pinning**: Tickets are valid only for HTTPS endpoints and contain the SHA-256 fingerprint of the remote node's certificate. Connecting followers pin this fingerprint during the Rustls/ring handshake; the advertised endpoint and certificate must both match.
- **Capabilities & Scope**:
  - A dedicated replication-scoped bearer token grants read access to contiguous journal records from a specified LSN and immutable chunks referenced by those records.
  - Ordinary authenticated client tokens cannot invoke follower mutation or replication-control endpoints.
  - A follower can never perform mutating writes on the primary; follower nodes strictly run in read-only replica mode (`403 read_only_replica`).
- **Revocation & Expiration**: Tickets can be revoked at any time by dropping the bearer token from the primary node's journaled config (`lg token revoke <token_id>`). Once revoked, ongoing and new replication sessions are rejected with `401 unauthorized`.
- **Reading and writing history are separate authorities.** A replication
  credential (`lg token mint --replication`) reads records and chunks. Delivering
  them, `POST /v1/replication/sync-commit` and `PUT /v1/blobs/{hash}`, needs a
  push credential (`lg token mint --replication-push`). Records are accepted
  only by a node started with `--accept-sync-replication`; every other node
  answers `403 replication_receive_disabled`, so no credential can splice
  history into a primary's journal. A receiver is a replica: clients may read
  but not write, and it cannot also pull from a primary.
- **Promotion.** `POST /v1/system/promote` is accepted from a running replica.
  Under the engine it journals the role records, including
  `replication.promoted_node` naming this node, and only then stops
  replication; pulled and pushed records are applied under the engine and check
  that flag first, so none lands after the node accepts its own writes. A
  promotion naming this node keeps it primary across restarts, whatever replica
  flags it is started with. Role records replicate like all history, which is
  why the record names a node: a follower never mistakes its primary's earlier
  promotion for its own.
- **Follower state.** Diagnostics report the follower worker's state
  (`streaming`, `retrying`, `resync_required`, `stopped`, `promoted`), its last
  error, and `replication_lag_lsn` against the primary's next LSN, which each
  records response now carries. On a primary the lag is that of the slowest
  recently seen follower.

### 7. Native OS Mount Architecture & Video Streaming
- **Windows WebClient Cache Behavior**: The built-in Windows WebDAV redirector (`net use Z: \\127.0.0.1@7700\dav`) materializes files into the local OS cache for media players that perform open-ended handle queries.
- **Direct HTTP Streaming Recommendation**: For high-bitrate 4K video playback with instant seeking, media players (VLC, mpv, browser) should access direct HTTP/HTTPS URLs (`http://127.0.0.1:7700/v1/objects/<name>`), which support byte-range `206 Partial Content` streaming without OS cache latency.
- **WinFsp / FUSE Path**: For fully native virtual file access where applications require low-level kernel-level seek passes without WebDAV redirector caching, a user-mode file system driver (WinFsp on Windows, FUSE on Linux/macOS) is the architectural roadmap path.

### 8. Optional HTTP Embedder & Multimodal Semantic Search
- **Zero-Weight Sidecar Model**: The single-binary daemon never links ML runtimes, native C++/CUDA libraries, or external vector databases. Semantic search is strictly opt-in via `--embedder-url` (pointing to a local or LAN Ollama `/api/embed`, `llama-server`, or OpenAI-compatible `/v1/embeddings` server running a multimodal embedder such as `google/embeddinggemma-2`).
- **Derived State Only (Delete Test Preserved)**: Embeddings (`object_embeddings`) and zero-shot category tags (`object_tags`) are stored solely in `index.db`, keyed by `(content_hash, model, dim)` and `(content_hash, model, tag)`. They are **never** written to the journal and **never** replicated. Stopping the node, deleting `index.db` and `staging/`, and restarting loses zero authoritative data; the background indexer rebuilds embeddings asynchronously when enabled. `lg-core` remains completely free of HTTP or ML dependencies.
- **Deduplicated Storage, Owner-Scoped Queries**: Keying vectors by `content_hash` deduplicates embedding work across identical content, while every query filters live objects strictly through the caller's owner-scoped `names` view so cross-account visibility is never leaked.
- **Encrypted Vault Boundary**: Matching thumbnail caching, persistent semantic indexing is disabled by default on encrypted vaults so plaintext-derived vectors and tags are never written to unencrypted `index.db`. Operators who explicitly accept plaintext-derived search metadata on disk must pass `--embedder-allow-encrypted`.
- **EmbeddingGemma-2 Protocol & Matryoshka Compression**:
  - Supports Matryoshka truncation to `dim` (default `256`, allowed `128 | 256 | 512 | 768`) followed by mandatory L2 re-normalization and finite-value validation.
  - Follows EmbeddingGemma-2 prompt formatting: text queries use `task: search result | query: {query}`, text/code/document snippets use `title: {title} | text: {snippet}`, and resized image payloads (≤640 px) are sent with no text prefix.
  - Computes zero-shot smart filter tags (`documents`, `receipts`, `pets`, `people`, `screenshots`, `nature`, `food`, `vehicles`, `code`) against cached anchor-prompt embeddings at index time so tag chip filtering requires zero embedder calls at query time.
- **Per-Model Score Cutoffs**: Cosine scores are not comparable between models, so the default `min_score` depends on the configured model and dimension. EmbeddingGemma-2 scores unrelated pairs near 0.58 at 256 dimensions, so its defaults are 0.77 (128), 0.67 (256), and 0.65 (512 and 768), and a smart tag must beat the object's mean anchor score by 0.07. Other models keep the permissive 0.22 cutoff and 0.24 tag threshold; callers can always pass `min_score`. Tags are computed at index time, so nodes indexed under the old thresholds keep their old tags until `POST /v1/search/reindex` runs with `clear: true`.
- **Content Only, Never Filename Alone**: Only JPEG/PNG/WebP images up to 20 MiB and known text/code files are embedded. Everything else (PDF, office documents, HEIC, audio, video, archives) and any file that is empty or fails to decode gets no vector, because an embedded filename scores close to almost any query. Such objects store an empty vector as a "processed" marker, so they count as indexed and are not retried; readers ignore it. Hybrid search still finds them by filename. Vectors made from filenames by older versions remain until a reindex with `clear: true`.
- **Searching Every Object**: A query computes its similarity to every stored vector of the model in one sequential read, then walks the caller's names once and keeps only the best results, so the whole library is searched and memory does not grow with it. An account with fewer than 2,000 objects looks up only its own vectors. Vectors of other accounts can be read this way, but a result always starts from one of the caller's own names. Measured on four server cores: about 0.17 s with 53,000 objects.
- **Long Batches, Bounded in Time**: Finding objects without a vector reads the whole index, so the indexer lists 512 at a time and works through them for at most 10 seconds before it lists again. New uploads are listed first and so wait no longer than that. The face scanner does the same.
- **One Failure per Batch**: An embedder error ends the batch, so an offline server is not hammered, and moves that file behind all other pending ones, so a file that always fails cannot block them. The face scanner does the same.
- **API & Graceful Degradation**:
  - `GET /v1/objects` accepts `mode=hybrid|semantic|lexical`, `tag=<smart_tag>`, and `min_score=<float>`. When the embedder is disabled or unreachable, `hybrid` seamlessly falls back to lexical matching without failing library browsing.
  - `GET /v1/search/status` reports embedder availability, active model/dim, indexed/pending counts, and available smart tags. Counts and tags cover the whole node for admins and only the caller's own files for everyone else; only admins get `last_error`, because it can quote a file.
  - `POST /v1/search/reindex` (admin-only) triggers an asynchronous re-scan of live objects (with optional `clear: true`).

### 9. People: Faces in Photos

Lets an account name a face once and then filter its photos by that person.
Status: **steps 1 (face detection and storage), 2 (naming and corrections) and 3 (filtering and the dashboard screens) are implemented; step 4 (suggested groups of unnamed faces) is design only.**

- **Separate Sidecar, Off by Default**: `--faces-url` points at an HTTP face server, because an image embedder such as EmbeddingGemma-2 describes a scene and cannot tell people apart. The daemon still links no ML runtime. The contract is one request per photo: `{"model", "image": "data:image/jpeg;base64,..."}` returns `{"faces": [{"box": [x, y, w, h], "score", "embedding": [...]}]}`, with boxes as fractions of the upright image. Status 422 means "this image can never be processed"; any other failure is retried later. The reference models are YuNet (detection, MIT) and SFace (128-dimension recognition, Apache-2.0).
- **What Is Authoritative**:

  | Data | Lives in | Reason |
  |---|---|---|
  | Face boxes, vectors, scan markers, face-to-person matches | `index.db` | Recomputed from the photos |
  | Person name, confirmed faces, "not this person" corrections | Journal, as `ConfigSet` records | Only the user can supply them |

  A confirmed face is journaled as `(content_hash, box)`, never as a vector or an index row id, so it still resolves after an index rebuild or a model change. `ConfigSet` already replays idempotently and compaction keeps only the latest value per key, so no new record kind is needed. Each person is one record under `people/<account>/<person>`; an empty value means deleted. An edit is acknowledged by the journal fsync alone, and matching runs afterwards.
- **Matching**: A face matches a person when its cosine similarity to any of that person's confirmed faces reaches the cutoff; of several people, the most similar wins, and the user's own answers always win. The default cutoff of 0.45 suits SFace: on 3,200 labelled LFW pairs it finds 96% of same-person pairs and none of the 1,600 different-person pairs. OpenCV's published 0.363 finds 99% but accepts about 1 stranger in 1,000, too many for a large library. Other models need their own `--faces-match-threshold`.
- **Keeping Matches Current**: `face_people` stores a fingerprint of everything a person's matches were computed from: the corrections, the vectors they resolve to, and the cutoff. A mismatch means recompute that person, whether the cause was an edit, a crash before matching, an index rebuild, a rescan or a replicated record. `face_matched_photos` marks the photos already compared, so new ones cost one comparison each. Neither needs a repair path of its own.
- **When the Confirmed Photos Are Deleted**: A person whose confirmed photos are all gone keeps the matches already found, but new photos are not recognized until another face is confirmed; the API reports this as `needs_face`. Those old matches do not survive an index rebuild, because the vector is deliberately not journaled.
- **One Scan per Distinct Photo**: `face_scans` is keyed by `(content_hash, model)` and records photos with no faces too, so nothing is scanned twice and duplicate uploads are free. Photos are sent upright (EXIF orientation applied) at up to 1600 px, because small faces disappear at the 640 px used for semantic embeddings.
- **Owner Isolation**: Face rows are shared by content, like embeddings, but every read starts from a live name in the caller's own namespace. People and matches are per account and are never compared across accounts; a credential without an account has no people.
- **Biometric Data**: Blocked on encrypted vaults unless `--faces-allow-encrypted` is passed. Rows for photos that are no longer live are pruned hourly; they are found through a read-only connection, and the engine is locked only to delete them, in small batches. Vectors are never returned by the API. A person's name and confirmed boxes are plain text in the journal, also on an encrypted vault, and leave it only at the first compaction after deletion.
- **Scale**: A face is a 512-byte vector, so 100,000 photos at 1.5 faces each is about 75 MB. A new photo's faces are compared with the account's named people only, not with every other face. Naming someone scans the unassigned faces once, linearly; an approximate nearest-neighbour index is not justified below several million faces. Measured on a laptop with 20,000 photos and 30,000 faces: naming a person takes about 0.2 s (2 s for the first, which compares every photo once), and a new photo adds about 0.1 s of background work.
- **Filtering**: `GET /v1/objects?person=<id>` narrows the listing, with the same keyset pagination and together with every other filter. It starts from the person's matches and finds their names through `idx_versions_content`, an index on `object_versions(content_hash)`, so its cost follows the number of photos of that person and not the size of the library: about 10 ms instead of 1.7 s in a synthetic index of a million photos. Every write maintains that index, and the first start after an upgrade builds it. Someone else's person id is answered like one that does not exist.
- **Dashboards**: Both show the feature only when `GET /v1/people` reports `active`. A person's `cover` is a face from a photo the user confirmed if there is one, cropped by the browser from the ordinary thumbnail. Thumbnails therefore have to be upright like the boxes, so they apply the EXIF orientation too. They are JPEG, or lossless WebP for an image that is really transparent, because the built-in WebP encoder is lossless only and makes a photo about five times larger.

### 10. Photo dates

The library timeline shows a photo under the day it was taken, not the day it was uploaded. Status: **implemented**.

- **Derived State Only (Delete Test Preserved)**: Dates live in `photo_dates` in `index.db`, one row per distinct content, and are never journaled or replicated. A row without a date means "read, and there is none", so nothing is read twice. After an index rebuild, and once after upgrading, every photo is read again.
- **Always On, Never in the Write Path**: This needs no external server, so there is no flag. A background task works in journal order and remembers its position in memory, so after an upload it lists only what was committed since, whatever the size of the library. It starts from the beginning at startup and once an hour, which costs one pass over the index and skips photos already read. A pass lasts at most 2 seconds, with a 1 second pause in between. Uploads are acknowledged exactly as before; the engine is locked only to store up to 64 dates at once.
- **What Is Read**: `DateTimeOriginal`, else `DateTimeDigitized`, from the EXIF data of JPEG, PNG and WebP files. The plain `DateTime` tag is ignored, because editing a photo changes it. The first 1 MiB is enough for JPEG and PNG; WebP keeps its EXIF data at the end, so it is read whole, up to 20 MiB. Bytes are verified like any other read, and a photo with a damaged chunk is skipped and tried again every hour. HEIC and videos are not read and keep their upload date.
- **No Time Zone**: `GET /v1/objects` returns `captured_at` as `YYYY-MM-DDTHH:MM:SS` by the camera's own clock. A photo taken at 11 pm belongs to that day wherever it is looked at, and most cameras do not record a zone. `dates_pending: true` says that a listed photo is still to be read; the dashboards then reload the page quietly, at most five times. The `from_unix_ms` and `to_unix_ms` filters still compare the upload time.
- **Encrypted Vault Boundary**: A date is content and `index.db` is not encrypted, so nothing is read on an encrypted vault and photos keep their upload date.
- **Lifetime**: Dates of permanently purged photos are deleted on the garbage collection interval. Photos in Trash keep theirs.
- **Newest First**: `GET /v1/objects?sort=newest` orders the whole library by date, with keyset pagination and together with every filter. `names.sort_at` holds each live file's date, the capture date read as UTC or else the commit time, and `idx_names_newest` orders it within an account. Both are derived. The index transaction that applies a record sets the date, and the one that stores a capture date moves the file, so the order is never behind the dates. A page is one index range: about 1 ms with 300,000 photos, instead of 6 s when sorting the account for every page. Maintaining it adds about 0.03 ms to a commit. A credential without an account has no such range and sorts every name on the node.
- **Cursor**: `next_after` is `<sort_at>:<name>` for this order. It is a position and not a file, so it stays valid when that file is deleted. A file whose date becomes known while someone pages can be missed or shown twice.
- **Who Uses It**: The dashboards ask for it in the grid, which is a timeline; their list view stays in name order. Name order is the default of the API, so the CLI, WebDAV and the SDKs are unchanged. Results ranked by meaning keep the order of their scores.
- **Upgrading**: An index marked with another schema version gets the column, all dates and the index in one transaction when it is opened, about 5 s for 300,000 files. This also repairs an index that went back to an older version for a while, which leaves the dates of new files empty.
- **Known Limit**: A capture date has no time zone and a commit time does, so where a page ends, a file without a capture date can be some hours out of place. Within a page the dashboards sort by the viewer's local time.

---

## Prior art worth studying

**Formats and engines:** restic (repository format, packfiles, check/repair —
closest thing to a reference implementation of our storage layer) · kopia
(small-blob packing, maintenance scheduling) · Perkeep/Camlistore (the conceptual
ancestor of this idea) · SeaweedFS (needle/volume design; the definitive answer
to what happens with a billion small files) · Garage (read the changelog around
their sled to LMDB/SQLite metadata migration) · OpenZFS (scrub semantics,
checksum-everything, `zpool status` as a model for honest health reporting) ·
Litestream (incremental SQLite shipping).

**Protocols and clients:** tus (resumable upload spec — adopt, do not invent) ·
Syncthing (device pairing UX, discovery, cross-platform packaging — our hardest
non-engineering problem) · rclone (what a gateway would have to satisfy).

**Correctness literature — read before writing the write path:** *All File
Systems Are Not Created Equal* (ALICE, OSDI 2014) · *Can Applications Recover
from fsync Failures?* (ATC 2020) and the PostgreSQL fsyncgate thread ·
*Protocol-Aware Recovery for Consensus-Based Storage* · SQLite "How SQLite Is
Tested" · the FoundationDB deterministic simulation talk.
