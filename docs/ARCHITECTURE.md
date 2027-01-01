# LocalGarage architecture

This is the implementation-oriented tour of LocalGarage. It explains how the
workspace is assembled, where data is authoritative, how a request moves
through the daemon, and what happens when a process or machine fails.

`DESIGN.md` is the locked architecture. If this guide and `DESIGN.md` ever
disagree, the locked design wins and this guide needs correction. The API is
specified in [`API.md`](API.md), and [`COMPATIBILITY.md`](COMPATIBILITY.md) says
what stays the same and which parts are experimental: replication, mounting, and
everything with AI.

## A one-minute tour

LocalGarage is a single Rust daemon with several thin clients. It stores large
payloads as immutable BLAKE3-addressed chunks, records logical object decisions
in a journal, and derives query-friendly SQLite state by replaying that
journal. User accounts, quotas, media classification, thumbnails, WebDAV, and
the two web applications are all views or clients of that same engine.

```mermaid
flowchart LR
    C["Clients\nCLI · SDK · WebDAV · browser · TUI"] -->|authenticated HTTPS| D["lg serve\nAxum daemon"]

    subgraph N["One LocalGarage node"]
        D --> A["Auth and ownership"]
        D --> O["Object and library API"]
        D --> U["Upload/session API"]
        D --> R["Replication API"]
        O --> E["Commit engine"]
        U --> E
        E --> B["blobs/\nimmutable chunks and packs"]
        E --> J["journal/\nauthoritative logical history"]
        J --> P["Replay\nstrict, idempotent"]
        P --> I["index.db\nderived SQLite view"]
        O --> I
        O --> V["Verified reads\nBLAKE3 + CRC + ranges"]
        V --> B
        D -. async .-> W["Workers\nscrub · GC · media · thumbnails"]
        W --> X["cache/\nderived thumbnails and metadata"]
    end

    style J fill:#29140f,stroke:#ff8a65,color:#fff
    style B fill:#10251a,stroke:#7ee787,color:#fff
    style I fill:#111b32,stroke:#79c0ff,color:#fff
    style X fill:#27200c,stroke:#e3b341,color:#fff
```

### Three questions to ask about any feature

1. **What is the commit point?** For logical writes, it is the journal fsync.
2. **Can the state be rebuilt?** `index.db`, `staging/`, sessions, and caches
   must not become hidden authorities.
3. **Can bytes be trusted before they are served?** A chunk must be verified
   against its content hash before any response body reaches a client.

Those questions are more important than whether a route is fast or whether a
screen looks polished. The UI is allowed to be delightful because the storage
boundary is deliberately boring.

## Repository map

The workspace keeps the storage engine independent from HTTP. This makes the
crash harness cheap and prevents web concerns from leaking into the commit
path.

```mermaid
flowchart TB
    subgraph Apps["Applications and clients"]
        CLI["lg-cli\nlg command"]
        TUI["lg-tui\noperator console"]
        RSDK["lg-sdk\nRust client"]
        PY["sdk/python\nPython client"]
        TS["sdk/typescript\nTypeScript client"]
        WEB["web/\nembedded + desktop UI"]
    end

    subgraph Service["Daemon boundary"]
        DAEMON["lg-daemon\nAxum · auth · TLS · workers"]
    end

    subgraph Core["Storage core"]
        CORE["lg-core\njournal · blobs · index · commit"]
    end

    subgraph Verification["Verification and operations"]
        TEST["lg-testkit\nfailpoints · crash harness · invariants"]
        OPS["scripts/ · Makefile · start-localgarage.*\ndeployment automation"]
        TUNNEL["ops/cloudflared\nloopback tunnel profile"]
    end

    CLI --> DAEMON
    TUI --> DAEMON
    RSDK --> DAEMON
    PY --> DAEMON
    TS --> DAEMON
    WEB --> DAEMON
    DAEMON --> CORE
    TEST --> CORE
    OPS --> DAEMON
    OPS --> WEB
    TUNNEL --> DAEMON
    TUNNEL --> WEB
```

| Area | Responsibility | Must not do |
| --- | --- | --- |
| `crates/lg-core` | Journal, record codec, commit coordination, blob/chunk storage, replay, derived index, durability abstraction | Depend on Axum, Tower, or HTTP; render UI; invent authorization |
| `crates/lg-daemon` | HTTP routes, authentication, TLS, range responses, upload orchestration, background workers, replication endpoints | Treat SQLite or a cache as the source of truth; stream unverified bytes |
| `crates/lg-cli` | Initialization, serving, user/token administration, library commands, maintenance commands, mount bridge | Bypass the daemon’s ownership and durability rules |
| `crates/lg-sdk` | Typed Rust API client, resumable upload, WebDAV/mount support, typed errors | Become a second storage engine |
| `crates/lg-tui` | Read-mostly operator console and authenticated maintenance client | Open the vault directly, invent credentials, block the render loop |
| `crates/lg-testkit` | Crash injection, restart/rebuild checks, invariant assertions | Hide a durability failure behind a unit-only test |
| `web/` | Embedded low-memory Preact UI and richer PC React/Vite/Bun UI | Duplicate auth, quota, upload, or ownership logic |

## The authority model

### Durable layout

```text
<data-dir>/
├── journal/
│   ├── 0000000000000001.jrn
│   ├── 0000000000000002.jrn
│   └── ...
├── blobs/
│   ├── ab/cd/<64-hex-blake3>
│   └── packs/
│       ├── <pack-id>.pack
│       └── <pack-id>.idx
├── cache/
│   └── thumbnails/
├── index.db
└── staging/
    └── <session-id>/
```

| Store | What it contains | Authority | Recovery behavior |
| --- | --- | --- | --- |
| `journal/` | Account, token, object, deletion, quota, config, and checkpoint records | **Authoritative logical history** | Losing it is fatal; replay must never silently invent it |
| `blobs/` | Immutable loose chunks and packed chunks addressed by BLAKE3 | Payload authority | Missing/corrupt bytes are reported and repaired from a verified peer when possible |
| `index.db` | Owner-scoped object rows, accounts, tokens, quota usage, cursors, media metadata, tombstones, node-local sessions | Derived materialized view | Delete and rebuild from the journal; only in-flight sessions are lost |
| `cache/` | Thumbnails and other regenerated media artifacts, deleted with the last copy of their photo | Derived cache | Evict, delete, or regenerate; encrypted vaults never leave plaintext thumbnail files |
| `staging/` | Resumable upload chunks before commit | Transient | Sweep on boot; abandoned work is not an acknowledged object |

> **The delete test:** stop the daemon, delete `index.db` and everything under
> `staging/`, restart or rebuild, and lose nothing except uncommitted uploads.

### Why metadata and bytes are separate

The journal is a control plane. It describes which object exists, who owns it,
which chunks form it, and what quota event was committed. The blob store is a
data plane. Bytes never pass through the journal commit engine and are never
copied into SQLite.

```mermaid
flowchart LR
    META["Logical metadata\nowner · name · manifest · quota"] --> JOURNAL["journal/\nfsynced records"]
    DATA["Payload bytes"] --> BLOBS["blobs/\nBLAKE3 chunks"]
    JOURNAL --> INDEX["SQLite replay"]
    BLOBS --> READ["verified range reader"]
    INDEX --> READ
    READ --> CLIENT["client response"]
    JOURNAL -. never stores .-> DATA
    INDEX -. never becomes .-> JOURNAL
```

## Write path: from bytes to an acknowledgement

This is the most important flow in the system. It applies to normal uploads,
Drop uploads, and the commit phase of resumable uploads.

```mermaid
sequenceDiagram
    autonumber
    participant C as Client
    participant H as HTTP/auth layer
    participant S as Session/staging
    participant B as Blob store
    participant J as Journal
    participant I as SQLite index
    participant W as Media workers

    C->>H: Authenticate and send bytes
    H->>S: Stream / stage bounded chunks
    S->>S: Hash and, when encrypted, store ciphertext metadata
    S->>B: Install each immutable chunk by BLAKE3
    B-->>S: Chunk durable and verified
    S->>J: Append ObjectCommit and QuotaUsage records
    S->>J: fsync journal segment
    Note over J: COMMIT POINT
    Note over J: Only now may success be returned
    J->>I: Apply records and advance last_applied_lsn in one transaction
    I-->>H: Derived index ready or replayable
    H-->>C: Acknowledged object
    H-)W: Queue classification, EXIF, and thumbnail work
    W-)I: Update derived media/cache status
```

### The write ordering invariant

```text
payload bytes durable in blobs/
        ↓
ObjectCommit references those verified chunks
        ↓
QuotaUsage is paired with the object decision
        ↓
journal frame is appended
        ↓
journal data is fsynced                 ← only acknowledgement boundary
        ↓
SQLite transaction applies record + cursor
        ↓
thumbnail and expensive metadata work runs asynchronously
```

If the process dies before the journal fsync, the object is unacknowledged and
staging/loose orphan cleanup may remove it. If it dies after the fsync, replay
must restore the object even when `index.db` is absent or the response never
reached the client.

### Failure matrix for the write path

| Failure point | Durable state after restart | Required result |
| --- | --- | --- |
| During upload/staging | Partial session only | Session may be swept; no visible object |
| After a loose chunk is installed, before commit | Chunk may be an orphan | No visible object; later GC may reclaim it |
| After journal append, before journal fsync | Non-durable tail | Record is not acknowledged and may be truncated |
| After journal fsync, before SQLite apply | Durable logical commit, stale index | Replay applies it exactly once |
| During thumbnail generation | Durable object, incomplete derived media | Original remains visible; UI shows pending/error state |
| During quota replication | Local durable object/quota | Synchronous Drop reports failure unless follower reaches target |

The crash test suite injects failures around these boundaries. A passing unit
test is not enough for a change that moves one of them.

## Read path and verified range streaming

Reads are owner-scoped and integrity-first. A `206 Partial Content` response is
not permission to skip verification: the selected chunks are verified before
their selected bytes are sent.

```mermaid
sequenceDiagram
    participant C as Client/browser
    participant A as Auth + owner scope
    participant Q as SQLite query
    participant M as Object manifest
    participant V as Verified reader
    participant B as Loose or packed blob

    C->>A: GET /v1/objects/{name} with optional Range
    A->>Q: Resolve visible name for authenticated owner
    Q-->>A: Object row or owner-scoped 404
    A->>M: Load manifest and requested byte range
    M->>V: Select intersecting chunk hashes
    loop Every selected chunk
        V->>B: Read loose or packed payload
        B-->>V: Bytes + pack CRC when packed
        V->>V: Verify CRC and BLAKE3
    end
    V-->>C: 200 or 206 with verified bytes
    Note over V,C: Verification failures become explicit errors.
    Note over V,C: Corrupt or partial bytes never look successful.
```

The same verified reader serves downloads, image originals, native browser
video seeking, WebDAV reads, and SDK range requests. It does not buffer an
entire object in an HTTP handler.

## Journal format and replay

### Framing

Journal segments are append-only and self-checking:

```text
segment header:
  magic LGJRNL01
  format version (u16)
  node id (16 bytes)
  first LSN (u64)
  creation timestamp (milliseconds)

record frame:
  frame length (u32)
  CRC32C (u32)
  record kind (u8)
  flags (u8)
  postcard payload (bounded, <= 1 MiB)
```

The LSN is derived from the segment’s first LSN and frame ordinal. It is not
reused after compaction. A bad tail is truncated at the last complete valid
frame; malformed records in a context that requires strict decoding abort the
operation rather than being silently skipped.

### Record families

| Kind | Record | Role |
| ---: | --- | --- |
| `1` | `ObjectCommit` | Owner-scoped object name, version, size, content hash, manifest, and user metadata |
| `2` | `ObjectDelete` | Logical deletion/tombstone decision |
| `3` | `ConfigSet` | Durable node configuration |
| `4` | `Checkpoint` | Replay/compaction checkpoint metadata |
| `5` | `QuotaUsage` | Committed per-user logical-byte accounting |
| account/token kinds | Account and API-token mutations | Identity, roles, enabled state, scopes, and password-verifier lifecycle |
| `128` and above | Optional annotations | Skippable only when the record is explicitly non-critical |

Unknown critical record kinds (`0..=127`) are a hard replay error. This is a
deliberate safety property: an older or damaged binary must not “successfully”
rebuild an index while silently dropping a security or ownership decision.

### Replay algorithm

```mermaid
flowchart TD
    START([Open data directory]) --> LOCK[Acquire single-instance lock]
    LOCK --> DB[Open or create derived SQLite index]
    DB --> CURSOR[Read last_applied_lsn]
    CURSOR --> HEADERS[Validate segment headers and ordering]
    HEADERS --> SCAN[Scan frames in LSN order]
    SCAN --> CRC{Frame complete and CRC valid?}
    CRC -- no, tail --> TRUNC[Truncate incomplete tail\nat last good offset]
    CRC -- no, malformed body --> ABORT[Abort with structured durability error]
    CRC -- yes --> KNOWN{Known record kind?}
    KNOWN -- unknown critical --> ABORT
    KNOWN -- optional --> NEXT[Skip optional annotation]
    KNOWN -- yes --> APPLIED{LSN <= cursor?}
    APPLIED -- yes --> NEXT
    APPLIED -- no --> TX[Apply record and cursor\nin one SQLite transaction]
    TX --> NEXT
    NEXT --> MORE{More frames?}
    MORE -- yes --> SCAN
    MORE -- no --> SWEEP[Sweep staging and expire node-local sessions]
    TRUNC --> SWEEP
    SWEEP --> READY([Serve requests])
```

Replay is idempotent. If the process dies after the durable journal commit but
before SQLite commits, the record is applied on restart. If it dies after the
SQLite transaction commits, the cursor prevents a second logical application.

### Rebuild is intentionally ordinary replay

`index.db` is not repaired by guessing from blob filenames. A rebuild starts
from LSN zero and applies the authoritative journal in order. This restores
accounts, ownership, object manifests, quotas, tombstones, and metadata; it
does not restore abandoned upload sessions or regenerated thumbnails.

## Compaction without moving the commit point

Compaction reduces journal history while preserving LSN monotonicity and crash
ordering. It copies live records to new segments; it does not edit old records
in place.

```mermaid
sequenceDiagram
    autonumber
    participant O as Compactor
    participant N as New journal segment
    participant J as Journal durability
    participant I as SQLite
    participant D as Old segments

    O->>N: Append strictly decoded live records
    O->>J: Sync new journal data
    Note over J: Copied records are durable before index moves
    O->>I: Apply copied records in one transaction
    I-->>O: Cursor reflects only durable copied history
    O->>D: Remove old segments through durability abstraction
    O->>J: Sync directory/removal where supported
    Note over D: A crash before removal leaves redundant old history.
    Note over D: It cannot leave an acknowledged object missing.
```

The failpoint order is observable and testable:

1. append copied records;
2. sync the new journal data;
3. apply the copied records to SQLite;
4. durably remove old segments.

The old segment is not removed before the copied data is durable, and SQLite is
not advanced beyond durable journal state. A crash can leave redundant old
segments, but it cannot create LSN reuse or acknowledged-write loss.

## Chunk store, packfiles, repair, and GC

### Loose chunks and deduplication

The canonical loose path is a two-level hash fanout:

```text
blobs/<first-two-hex>/<next-two-hex>/<full-blake3>
```

Deduplication is content verification, not a size shortcut. If a candidate
already exists, LocalGarage verifies its BLAKE3 hash before accepting it. A
same-length corrupt file is not a valid existing chunk.

### Packfiles

Packfiles trade directory entries for sequentially written immutable groups.
Each entry contains its hash, length, payload, and CRC32C. A pack scan validates
both CRC32C and BLAKE3. A pack index is only usable after its referenced entry
passes verification.

```mermaid
flowchart TD
    CHUNK["Verified loose chunk"] --> ELIGIBLE{Eligible for packing?}
    ELIGIBLE -- no --> LOOSE["Keep loose"]
    ELIGIBLE -- yes --> PRESENT{Already represented by\na valid pack entry?}
    PRESENT -- yes --> LOOSE
    PRESENT -- no --> WRITE["Write pack entry\nwith hash + length + CRC"]
    WRITE --> SYNC["Sync pack file and directory"]
    SYNC --> INDEX["Publish pack index"]
    INDEX --> READ["Read path verifies CRC + BLAKE3"]
    READ -- failure --> REPAIR["Fetch peer bytes\nverify before replacement"]
    REPAIR --> LOOSE_OVERRIDE["Install verified loose override"]
    LOOSE_OVERRIDE --> INVALIDATE["Invalidate stale pack index entry"]
    INVALIDATE --> READ
```

During repair, a verified loose copy takes precedence over a stale packed
entry. The original is not replaced by bytes that merely arrived from a peer;
peer bytes are hashed locally first. Packed corruption is visible to scrub,
which checks packed payloads as well as loose files.

### Tombstone-based collection

Logical deletion and physical unlinking are deliberately separate.

```mermaid
stateDiagram-v2
    [*] --> Referenced
    Referenced --> Tombstoned: last logical reference removed
    Tombstoned --> Referenced: new object references hash\n(resurrect atomically)
    Tombstoned --> GracePeriod: tombstone ages
    GracePeriod --> Deleted: GC verifies no references\nand unlinks durably
    Deleted --> [*]
```

GC never unlinks a chunk in the same transaction that drops its last logical
reference. This protects concurrent writers, replay, and crash recovery.

## Replication and followers

> Experimental: not part of the promises for 1.0, which is a single node. A
> follower is not a replacement for a backup.

Replication is strict log shipping plus verified blob transfer, not a best-effort
event stream.

```mermaid
sequenceDiagram
    participant L as Leader
    participant F as Follower
    participant C as Follower cursor
    participant P as Blob transfer

    L->>F: Request records from exact start LSN
    F->>F: Check history floor and contiguous availability
    F-->>L: start, end, continuation, floor, resync_required
    alt History unavailable or gap
        L-->>F: Explicit full-resync error
    else Records available
        loop Each contiguous metadata record
            L->>F: Journal record
            F->>P: Download every referenced chunk
            P-->>F: Bytes
            F->>F: Verify BLAKE3 locally
            F->>F: Apply metadata only after all chunks verify
            F->>C: Advance follower continuation LSN
        end
        F-->>L: Reached requested target LSN
    end
```

### Replication rules

- The response declares the requested start, returned end, follower
  continuation LSN, journal history floor, and resync-required state.
- Gaps, malformed frames, unknown critical kinds, and unavailable history are
  rejected; they are never silently skipped.
- Every referenced chunk is downloaded, hash-verified, and re-verified from
  local storage before its metadata record is applied.
- A record application is all-or-nothing when any chunk transfer fails.
- Synchronous replication succeeds only after the follower reaches the target
  LSN requested by the leader **and** holds the leader's record there. Before
  trusting the follower's position, the leader compares one overlapping
  record: the record at the target if the follower is already past it,
  otherwise the follower's last record. A follower acknowledges a record at
  an LSN it already holds only when it is identical to its own; a different
  record is `replication_history_diverged` (409), and the leader reports
  `sync_replication_history_diverged` instead of acknowledging the write.
- The leader pushes one chunk at a time and reads the journal in bounded
  pages, so catching a follower up does not hold every referenced chunk in
  memory. Blob and sync-commit routes accept a full chunk and a full journal
  record respectively.
- Replication mutation endpoints require the dedicated replication scope.
  Ordinary user bearer tokens cannot invoke them.
- Followers are read-only for non-replication routes. Account/object metadata
  can be read from a follower after replication, but user mutations remain on
  the leader.
- Retention-floor violations return an explicit full-resync condition.

This makes a lagging follower noisy and recoverable rather than deceptively
“healthy.”

## Accounts, sessions, ownership, and quotas

### Identity boundary

Accounts are journaled. Passwords are stored as Argon2id verifiers, never as
plaintext. API tokens are opaque. One that belongs to an account may do what the
account may do; a node token is an administrator without an account; replication
has two kinds of its own, which open nothing else.

```mermaid
flowchart LR
    LOGIN["POST /v1/auth/login"] --> VERIFY["Argon2id verification"]
    VERIFY --> STATE{Enabled and\npassword state valid?}
    STATE -- disabled --> DENY["401/403 structured auth error"]
    STATE -- temporary password --> RESET["Mandatory CSRF-protected\npassword reset"]
    STATE -- normal --> SESSION["Secure HTTP-only browser session"]
    RESET --> SESSION
    TOKEN["Bearer token"] --> SCOPE["Token scopes"]
    SESSION --> OWNER["Authenticated account context"]
    SCOPE --> OWNER
    OWNER --> FILTER["Every object/library/WebDAV query\ngets owner scope"]
    FILTER --> RESULT["Own rows only\nunless admin global view"]
```

Browser sessions are node-local and disposable; their existence never becomes
part of the durable storage history. Browser mutations require CSRF protection,
secure HTTP-only cookies, expiry, and SameSite controls. WebDAV Basic auth uses
the username plus a user-scoped API token as the password.

### Ownership and names

The logical key is `(owner_id, name)`, not `name` alone. Two users can own the
same visible path without observing each other’s metadata or bytes. The API
does not expose the internal account prefix.

```text
internal logical namespace: users/<account-id>/<relative-name>
user-visible namespace:     <relative-name>
physical payload namespace: blobs/<hash-fanout>/<hash>
```

The owner filter is applied to list, GET, HEAD, DELETE, resumable sessions,
thumbnails, library facets, and WebDAV. Authorization is checked before path
resolution so an unauthorized user cannot use timing or error differences to
discover another user’s object.

### Logical quota versus physical deduplication

Quota is counted in logical plaintext bytes per owner. Physical usage is a
node-wide metric after deduplication. Identical content uploaded by two users
can share physical chunks while consuming quota for both users. Overwritten
versions, kept for 30 days, share the quota with live files but give way to
them, oldest first. Files in Trash do not count.

```mermaid
flowchart LR
    A["Alice object\n10 MiB logical"] --> AA["Alice quota +10 MiB"]
    B["Bob object\n10 MiB logical"] --> BB["Bob quota +10 MiB"]
    A --> HASH["Same BLAKE3 chunks"]
    B --> HASH
    HASH --> PHYS["One physical chunk set\nnode-wide usage ~10 MiB"]
```

Object commit and its `QuotaUsage` record share one journal fsync boundary.
In-memory reservations are temporary admission control only; replayed durable
usage is the authority and reconciles short bodies, failed uploads, restarts,
index rebuilds, and synchronous replication.

### Administrator and member lifecycle

Fresh initialization requires an administrator. An admin can create a member
with an optional logical-byte quota. The generated password is returned once;
the account is marked `must_change_password` and cannot browse the library
until the user completes a password reset.

```mermaid
stateDiagram-v2
    [*] --> BootstrapAdmin
    BootstrapAdmin --> ActiveAdmin: secure password set
    ActiveAdmin --> TemporaryMember: admin creates user
    TemporaryMember --> ActiveMember: first login + password reset
    ActiveMember --> Disabled: admin disables user
    Disabled --> ActiveMember: admin re-enables user
    ActiveMember --> Deleted: admin deletes user
    Disabled --> Deleted: admin deletes user
    Deleted --> Disabled: admin sets a new password
    ActiveAdmin --> ActiveAdmin: quota/user administration
```

Deleting an account forgets its password and revokes its tokens, but keeps the
record and the files: ownership has to stay reconstructable from the journal.

An administrator cannot disable or delete the account used for the current
admin session. The UI should disable that action, and the daemon remains the
final enforcement point for CLI, SDK, WebDAV, and direct API callers.

## Encrypted uploads and resumable sessions

Encryption changes the payload representation, not the durability contract.
The vault uses the existing Rust crypto stack: Argon2id-derived keys and
ChaCha20-Poly1305 with the configured vault salt and scheme marker.

```mermaid
sequenceDiagram
    participant C as Client
    participant S as Resumable session
    participant E as Encryption layer
    participant B as Blob store
    participant J as Journal

    C->>S: Upload bounded plaintext chunk
    S->>E: Encrypt using vault rules
    E-->>S: Ciphertext + ciphertext hash/length
    S->>B: Stage/install ciphertext safely
    C->>S: Commit session
    S->>E: Decrypt staged chunks for plaintext size/hash
    E-->>S: Verified plaintext manifest
    S->>J: Append object and quota records
    J->>J: fsync
    J-->>C: Acknowledge
```

Resumable chunks use the same fixed bounded chunk policy as streaming uploads.
`GET` on a session lists the chunks that have arrived, so a client that lost the
connection sends only what is missing. The session stores ciphertext hashes and
lengths, but commit derives the
plaintext size and content hash before producing object metadata. Wrong-key or
tampered ciphertext errors abort the record; they cannot create a partial
object. Encrypted thumbnail artifacts are encrypted cache files, never
plaintext copies of the original.

## HTTP API shape

Requests, fields and errors are specified in [`API.md`](API.md). The daemon is
the single policy boundary. Both web clients and all SDKs use the
same API, so a UI improvement does not create a second authorization model.

| Route family | Purpose | Key policy |
| --- | --- | --- |
| `/v1/auth/*` | Login, logout, current user, password change | Browser CSRF/session rules; bearer clients use tokens |
| `/v1/objects/*` | List, create, read, range, HEAD, delete; writes may depend on `If-Match` and `If-None-Match` | Owner-scoped; verified reads; admin global view is explicit |
| `/v1/uploads/*` | Bounded resumable sessions | Session owner is checked on every operation |
| `/v1/thumbnails/*` | Thumbnails; 415 for images none can be made of | Owner check plus cache/original integrity check |
| `/v1/system/*` | Pack, scrub, GC, compact, metrics, capacity | Admin scope; mutation disabled on followers |
| replication routes | Strict record/chunk synchronization | Dedicated replication scope; exact LSN continuity |
| WebDAV methods | Filesystem-like client access | Username + user-scoped token; same owner checks |

### Library query behavior

`GET /v1/objects` is a view over object rows, not a separate media store. It
filters by kind (`photo`, `video`, `audio`, `document`, `archive`, `code`,
`other`), name, prefix, upload date, MIME type and size, and sorts by name or by
the day a photo was taken.

Pages continue after a stable key, `(name)` or `(date, name)`, so a large library
stays responsive while new uploads arrive, and the daemon reads it page by page, never all at once.

## Media catalog and filesystem performance

### One namespace, several views

Photos, videos, files, recent uploads, and admin storage are filters over one
object namespace. They do not create separate physical directories or duplicate
blob ownership.

```mermaid
flowchart TD
    OBJ["Owner-scoped object rows"] --> CLASS["Media classifier\nMIME + extension + signature"]
    CLASS --> PHOTO["Photos view"]
    CLASS --> VIDEO["Videos view"]
    CLASS --> FILES["Files/documents view"]
    OBJ --> RECENT["Recent uploads view"]
    OBJ --> ADMIN["Admin usage/capacity view"]
    CLASS -. async metadata .-> META["Dimensions · duration · EXIF\nderived catalog fields"]
    META --> PHOTO
    META --> VIDEO
```

### Photo path

1. Classify from MIME, extension, and file signature.
2. Extract dimensions and available EXIF capture time asynchronously.
3. Generate a bounded thumbnail keyed by content hash and size: JPEG, or lossless
   WebP when the image is transparent.
4. Atomically install the thumbnail through the durability abstraction.
5. Keep the original untouched and serve it through the verified range reader.

Thumbnail generation is bounded and single-flight: concurrent requests for the
same `(content_hash, size)` share one work item. A failed thumbnail never hides
or invalidates an acknowledged original.

### Video path

Videos are classified and expose available metadata, but the first release does
not bundle ffmpeg or a large native decoder. The browser’s `<video>` element
uses verified HTTP range requests for seeking. Server-side poster generation is
deferred.

### Filesystem and memory rules

- Hash fanout and packs reduce inode pressure for large libraries.
- SQLite queries use keyset pagination and owner/kind/date/name indexes.
- HTTP handlers stream ranges; they do not buffer full objects. All downloads
  together hold at most 32 verified chunks, however many clients there are and
  however slowly they read. Other limits are listed in DESIGN.md under "One
  client cannot take the daemon away from the others".
- Blocking file I/O, hashing, decoding, and thumbnails run through
  `spawn_blocking` with bounded worker concurrency.
- The daemon uses a process-local Moka cache for generated thumbnails. It is
  weighted by encoded bytes, bounded to 32 MiB, and expires idle entries after
  ten minutes. Concurrent misses for the same content hash and transform share
  one generation; failures are evicted immediately.
- Diagnostics use a five-second Moka cache with an explicit fresh-scan bypass.
  Both cache families are disposable and are observable separately from
  logical usage and physical deduplicated usage.
- Pack creation, repair, replacement, deletion, and thumbnail writes sync via
  the `Durability` abstraction.
- The free-space floor is enforced before operations that need new durable
  bytes: `max(1 GiB, 2% of the volume)`.

## Frontend architecture: universal fallback and enhanced PC client

The API and storage model are shared. The runtime bundle is allowed to differ
because Termux and a desktop browser have different resource budgets.

```mermaid
flowchart LR
    BROWSER["Browser"] --> EMBED["/app\nembedded Preact bundle"]
    BROWSER --> DESKTOP["PC dashboard\nReact + Vite + shadcn-style primitives"]
    EMBED --> DAEMON["127.0.0.1:7700\nLocalGarage API"]
    DESKTOP --> BUN["Bun production server\n127.0.0.1:3001"]
    BUN -->|proxy /v1/*| DAEMON
    EMBED --> API["same auth, library, upload, quota API"]
    DESKTOP --> API
```

### Embedded UI

The embedded Preact/TypeScript bundle is offline-capable, dependency-light, and
safe for the single-binary Termux fallback. It provides login, Photos, Videos,
Files, upload progress, quota, and admin account views using local
shadcn-style primitives and CSS tokens. It has no CDN fonts, JavaScript, or
external identity provider dependency.

### Desktop UI

The PC target is a richer React/Vite application with Bun for development and
production static serving. It can use more animation, virtualization, richer
panels, and enhanced navigation without changing the daemon’s policy. Bun
proxies `/v1/*` and keeps the daemon as the authority. The Vite development
server is for local development, not a production tunnel origin.

Both UIs provide:

- responsive light and dark dashboard and accessible loading/error/empty states;
- Photos and Videos gallery views over the common library query;
- Files and recent-upload list views;
- debounced filters, cursor pagination, lazy thumbnails, and windowing for
  large result sets;
- range-backed native video playback;
- resumable uploads with bounded concurrency, retry, cancellation, and
  progress;
- admin-only account creation, temporary-password handoff, disable/delete,
  quota editing, total device capacity, logical usage, and per-user usage.

## TUI architecture

`lg-tui` is an operator console, not an alternate daemon. It uses one bounded
HTTP client for its lifetime, validates TLS by default, and has an explicit
`--insecure` escape hatch only for development.

```mermaid
flowchart TD
    INPUT["Keyboard input"] --> STATE["State model"]
    REFRESH["Refresh worker"] --> STATE
    TELEMETRY["Telemetry worker"] --> STATE
    STATE --> RENDER["Render loop"]
    STATE --> FILTER["Cached object filter"]
    FILTER --> RENDER
    ACTION["Admin/operator action"] --> CLIENT["Bounded reqwest client"]
    CLIENT --> DAEMON["Authenticated LocalGarage API"]
    DAEMON --> REFRESH
    RENDER --> SCREEN["Terminal"]
    RENDER -. never performs .-> BLOCKING["Network or filesystem blocking"]
```

Refresh and telemetry work are coalesced outside rendering, so a slow node
cannot create an unbounded task backlog. Remote node telemetry is labeled as
remote; local CPU/RAM/disk values describe the TUI host only. Terminal raw mode
has an explicit cleanup path on success, error, and interrupt.

The launcher, token, and P2P panels present commands or guidance for minting
real values on the daemon host. The TUI never invents a usable token or ticket.
P2P tickets require HTTPS and certificate fingerprint pinning.

## Deployment topology

### Local PC, Linux, and Termux

```mermaid
flowchart LR
    subgraph Host["Windows · Linux · macOS · Termux"]
        LAUNCH["start-localgarage.*\nMakefile / bootstrap scripts"] --> INIT["init data directory\nbootstrap admin"]
        INIT --> LGD["lg serve\nloopback 127.0.0.1:7700"]
        LGD --> EMBED["embedded /app"]
        BUN["optional Bun desktop server\n127.0.0.1:3001"] --> LGD
    end
    USER["Local browser / CLI / SDK"] --> EMBED
    USER --> BUN
```

The authenticated launcher initializes the data directory if necessary, reads
or creates bootstrap credentials, mints one administrator token when it creates a
vault, and starts the daemon. It never persists a plaintext secret. On a PC,
Bun can serve the enhanced desktop bundle; on Termux or a minimal host, the
embedded `/app` remains the fallback. `make serve` assumes an existing vault;
`make clean` must not delete data; an explicit confirmation is required for a
purge.

### Cloudflare Tunnel

```mermaid
flowchart LR
    CF["Cloudflare edge\nTLS, WAF, rate limits"] --> DHOST["storage.example.com"]
    CF --> UIHOST["dashboard.example.com"]
    DHOST --> DORIGIN["127.0.0.1:7700\nLocalGarage API / WebDAV"]
    UIHOST --> UIORIGIN["127.0.0.1:3001\nBun desktop server"]
    UIORIGIN --> DORIGIN
    DORIGIN --> VAULT["LocalGarage data directory"]
```

The tunnel is transport exposure, not an authentication boundary. Keep both
origins loopback-only, use HTTPS at the public edge, bypass caching for daemon
responses and `/v1/*`, rate-limit login/uploads/password changes, and never
use the Vite development server as the production origin. WebDAV and SDK
clients must receive HTTPS as well.

### Platform durability abstraction

The engine uses one `Durability` contract so the write ordering is shared
across operating systems:

| Operation | Unix | Windows |
| --- | --- | --- |
| File data sync | `fsync`/equivalent | `FlushFileBuffers` |
| Atomic replacement | rename + directory sync | `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING \| MOVEFILE_WRITE_THROUGH` |
| Directory sync | supported where available | documented platform limitation behind abstraction |
| Single writer | advisory lock | advisory lock |

Filesystems that cannot provide the required advisory locking are rejected with
a clear durability error rather than silently degrading to unsafe multi-writer
behavior. `init` also probes the filesystem before creating anything: a
network mount (SMB/CIFS, NFS, mapped drives and UNC shares) is refused, FAT32
and exFAT are refused unless the operator passes `--allow-unsafe-filesystem`,
and an unrecognised filesystem is accepted with a warning. Existing data
directories are never refused at open; `serve` logs the limitations and
diagnostics report `filesystem_type`, `filesystem_class`, and
`filesystem_warnings`. See DESIGN.md, "Filesystem capability probe".

## Recovery and operations

### Index rebuild

```text
stop the daemon
remove index.db
remove everything under staging/
start the daemon
→ validate journal
→ replay records from LSN 0
→ reconstruct accounts, objects, owners, quotas, tombstones
→ sweep transient sessions
→ regenerate thumbnails/media catalog work asynchronously
```

### Corrupt or missing chunk

1. The verified reader detects the mismatch before sending the body.
2. The daemon returns an explicit corruption/missing-data error.
3. Scrub reports the chunk and pack location if applicable.
4. Restore the object from a backup by uploading it again: the same bytes get the
   same chunks, and the damaged ones are replaced. With a second node
   (experimental), a verified peer repair does this by itself.
5. The original logical metadata remains intact; repair never silently changes
   ownership or object names.

### Compaction crash

1. A crash before new journal sync leaves old history authoritative.
2. A crash after journal sync but before SQLite application leaves replayable
   copied records.
3. A crash after index application but before old-segment removal leaves
   redundant history.
4. A crash during removal is recovered through the durability abstraction and
   strict segment validation.

The result is extra work, never an acknowledged write disappearing or an LSN
being reused.

### Replication retention floor

If a follower asks for history below the leader’s retained floor, the leader
returns `resync_required` and the floor explicitly. It does not return a
shorter stream and claim success. Full resync is a visible operational event.

### Storage reporting

The admin dashboard distinguishes:

- physical capacity, used, and available bytes on the device;
- node-wide physical deduplicated bytes;
- logical bytes used by all accounts;
- each user’s allocated quota, used bytes, and remaining bytes;
- thumbnail cache bytes and worker status.

An unlimited admin quota is a policy value, not a claim that the disk is
infinite. The UI should show the device’s real capacity and overall usage while
still showing the admin’s quota as unlimited.

## Testing architecture

The test suite treats crashes and rebuilds as first-class behavior.

```mermaid
flowchart TB
    CHANGE["Durability-affecting change"] --> FP["Failpoint placement"]
    FP --> HARNESS["lg-testkit crash harness"]
    HARNESS --> KILL["Kill process at boundary"]
    KILL --> RESTART["Restart daemon / rebuild index"]
    RESTART --> INV["Invariant checker"]
    INV --> ACK["Every acknowledged object\nexists and verifies"]
    INV --> NOHALF["No unacknowledged object\nis half-formed"]
    INV --> CURSOR["SQLite cursor never\npasses durable journal"]
```

### Required test families

- record framing, strict unknown-kind rejection, and replay idempotence;
- compaction ordering, no LSN reuse, and old-segment crash recovery;
- same-length corruption, packed CRC/BLAKE3 corruption, repair, scrub, and
  pack creation/deletion crashes;
- missing/corrupt chunks rejected before bytes are streamed;
- contiguous replication, target-LSN verification, retention-floor resync,
  malformed records, and replication authorization;
- account/password/session/CSRF/disabled-user/admin permission behavior;
- two users sharing physical chunks while retaining isolated logical objects;
- owner-scoped list/GET/HEAD/DELETE/uploads/thumbnails/WebDAV;
- encrypted streaming and resumable upload round trips, wrong-key failures,
  and encrypted thumbnail cache behavior;
- quota persistence across restart, rebuild, short bodies, failed uploads,
  crash windows, and synchronous Drop replication;
- media classification, EXIF/dimensions, thumbnail reuse/eviction/failure,
  and browser-compatible video range reads;
- large-library cursor pagination and server-side filter/facet correctness;
- platform durability and single-instance locking;
- SDK, CLI, TUI, WebDAV, embedded frontend, and desktop frontend integration.

### Local verification commands

```powershell
cargo test --workspace --no-fail-fast
cargo test -p lg-testkit --profile crash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings

cd web
bun install
bun run typecheck
bun run build
cd ..
.\e2e-smoke.ps1
```

The exact CI workflow is the final authority for matrix/platform-specific
checks. Documentation changes should still keep Mermaid fences balanced and
links repository-relative.

## Non-goals and deliberate boundaries

LocalGarage intentionally does not become:

- an S3-compatible service;
- a distributed consensus system, Raft implementation, or erasure-coded
  cluster;
- a Pingora replacement for Axum;
- a second content-addressing scheme based on bao/bao-tree;
- a cloud identity provider or public registration service;
- an ffmpeg distribution, server-side video transcoder, or location map;
- a machine-learning runtime: finding faces and searching by meaning are left to
  a separate, optional server that the daemon asks over HTTP;
- a physical `users/alice` and `users/bob` blob tree.

These boundaries keep the journal/blob/index invariants testable and keep the
single-binary Termux deployment viable.

## Verified backup and new-target restore

Backups are directory bundles coordinated by the daemon. They are not an
archive format and they never become a second authority.

```mermaid
sequenceDiagram
    autonumber
    participant A as Admin client
    participant D as Backup coordinator
    participant J as Journal
    participant F as Immutable files
    participant T as Temporary bundle
    participant P as Published bundle

    A->>D: POST /v1/system/backups {name}
    D->>J: fsync and capture cutoff LSN
    D-->>A: 202 {job_id}
    D->>F: Copy retained journal segments and payloads
    D->>T: Hash every copied file
    D->>T: Sync files and manifest
    D->>P: Atomic publish of completed manifest
    P-->>A: GET status = completed
```

Only one backup runs per daemon. The coordinator pauses GC, pack removal, and
journal compaction while the copy is in progress, but ordinary reads and
writes continue. A segment is copied only through the captured cutoff length;
writes after the cutoff cannot leak into the bundle. A temporary directory
without a complete, versioned manifest is never restorable.

```text
lg serve <DATA_DIR> --backup-root <BACKUP_ROOT>
lg backup start <ENDPOINT> <NAME> --token <ADMIN_TOKEN>
lg backup status <ENDPOINT> <JOB_ID> --token <ADMIN_TOKEN>
lg verify-backup <BUNDLE_DIR>
lg restore <BUNDLE_DIR> <EMPTY_TARGET_DIR>
lg doctor <DATA_DIR> [--json]
```

Verification checks the manifest version, every file size, every BLAKE3 hash,
the aggregate byte count, safe relative paths, and that every chunk a retained
version needs is in the bundle. Creating a backup fails on a damaged or missing
payload and names the files, unless `--allow-damaged` accepts that. Restore never
copies `index.db` or `staging/`; it copies journal/blob payloads, opens the new
directory, replays from LSN zero, and scrubs before reporting success. The
destination must be new or empty. Encrypted bundles remain ciphertext-only;
`SALT` and encryption metadata are copied, but keys and plaintext are not.

## Security events, diagnostics, and operator visibility

Security mutations and backup outcomes append a redacted `SecurityEvent` to the
authoritative journal. SQLite derives the audit table transactionally with the
cursor, so deleting `index.db` restores the audit history. Events contain
stable IDs, actor/target IDs, action/result, time, correlation ID, and bounded
sanitized detail; they never contain passwords, bearer secrets, encryption
keys, request bodies, or full object names.

```mermaid
flowchart LR
    MUTATION["Admin or backup mutation"] --> LIMIT["Process-local rate limiter"]
    LIMIT -->|allowed| COMMIT["Journal fsync\nstate + SecurityEvent"]
    LIMIT -->|blocked| HTTP429["429 + Retry-After"]
    COMMIT --> AUDIT["SQLite audit projection"]
    AUDIT --> API["GET /v1/admin/audit\nkeyset by LSN, max 200"]
    COMMIT --> METRICS["Low-cardinality counters"]
    DIAG["GET /v1/system/diagnostics"] --> SCRUB["Last completed scrub"]
    SCRUB --> HEALTH["Sanitized health state"]
```

`GET /v1/health` stays unauthenticated and intentionally small. Detailed
diagnostics and audit history require administrator authorization. Diagnostics
report the last completed scrub; `?fresh=true` runs a full one first, which reads
all stored data. They report
journal/index cursors, recovery state, payload integrity, missing live chunks,
quotas, physical capacity, sessions, staging bytes, replication state,
backup placement warning, durability implementation, and lock status without
revealing secrets or arbitrary host paths.

Account disable, delete, password reset, and revoke-all immediately remove
browser sessions and user tokens. An administrator cannot disable or delete
itself, and the last enabled administrator is protected. Limits on failed
sign-ins are in DESIGN.md, "One client cannot take the daemon away from the
others"; password and administrator mutations are limited to thirty per
account per ten minutes. Counters are deliberately process-local and are not
part of the journal.

## Terminology cheat sheet

| Term | Meaning |
| --- | --- |
| Commit point | Journal data fsync that makes a logical write acknowledgeable |
| Manifest | Object’s ordered inline/chunked content description |
| LSN | Monotonic journal sequence number; never reused |
| Derived index | SQLite view rebuilt from journal replay |
| Loose chunk | One BLAKE3-addressed payload file |
| Pack entry | A chunk stored inside an immutable pack with CRC and hash |
| Tombstone | Grace-period marker for a chunk with no current logical references |
| Logical usage | Plaintext bytes charged to one account’s quota |
| Physical usage | Node-wide bytes after deduplication and pack layout |
| Owner scope | Authenticated account filter applied before object resolution |
| Continuation LSN | Follower’s next required journal position |
| Resync floor | Earliest LSN still available for incremental replication |
| Embedded UI | Low-memory Preact app served by the daemon at `/app` |
| Desktop UI | React/Vite bundle served by Bun and proxying the same daemon API |

## Change checklist

Before changing a storage or API path, answer these questions:

1. Where is the commit point, and can success escape before it?
2. What is on disk if the process dies at every await/failpoint?
3. Does replay produce the same index state twice?
4. Does deleting `index.db` and `staging/` preserve all acknowledged state?
5. Does the design hold on Windows through `Durability`?
6. Which crash-injection test proves the boundary?
7. Does the owner scope apply before names, thumbnails, ranges, and errors are
   resolved?
8. Is the change still inside the explicit non-goals?

If one answer is unclear, update `DESIGN.md` first or stop and investigate.

