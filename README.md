# LocalGarage (`lg`) — v0.7.2

[![Rust](https://img.shields.io/badge/rust-stable-brightgreen.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](LICENSE)
[![Status](https://img.shields.io/badge/status-v0.7.2-blue.svg)]()

> **A durable, content-addressed storage engine in a single binary.**  
> Turn any ordinary machine — Windows PC, Linux box, macOS, NAS, or Raspberry Pi — into a verifiable network storage endpoint for your LAN.

> 📚 **New here?** Start with the [architecture guide](docs/ARCHITECTURE.md),
> the [documentation index](docs/README.md), and the locked
> [system design](DESIGN.md).

---

## Why LocalGarage?

Most local storage either pretends to be AWS S3 (dragging in immense complexity, XML, multi-layer abstractions, and fragile edge cases) or relies on plain network file shares (SMB/NFS) with zero immutability, no content verification, and silent bitrot.

**LocalGarage is built with a single prime directive:**

$$\text{Correctness First} \succ \text{Simplicity Second} \succ \text{Performance Third}$$

* **Single Binary, Zero Setup**: Starts with a single directory and port. No external databases, no Docker required.
* **Content-Addressed Blobs**: Payloads are split into 4 MiB chunks hashed with **BLAKE3**. Automatic chunk-level deduplication across the entire node.
* **Append-Only Journal**: The journal is the single source of truth. Writes are only acknowledged after a durable filesystem sync (`fsync`).
* **Derived SQLite Index**: `index.db` is purely a disposable materialized view. You can delete it at any time and reconstruct it deterministically from the journal.
* **Cryptographic Integrity & Bitrot Detection**: Every chunk is cryptographically verified against its BLAKE3 hash *before* reaching the client. Background scrubbers detect disk corruption and automatically heal damaged chunks from replica peers.
* **Zero-Config LAN Security (TLS)**: Auto-generates local X.509 certificates and SHA-256 fingerprints with pure Rust (`rcgen`/`rustls`). No public domain, dynamic DNS, or Let's Encrypt needed.
* **HTTP Range Reads**: Native `206 Partial Content` support for streaming audio, video, ML model weights, and large datasets.
* **Resumable Multipart Uploads**: Reliable session-based chunk staging for multi-gigabyte files.

---

## Architecture Overview

```text
                               ┌─────────────────────────────┐
                               │   CLIENTS / APPLICATIONS    │
                               │  SDK │ CLI │ REST │ Scripts │
                               └──────────────┬──────────────┘
                                              │ HTTPS / REST (Axum)
                                              ▼
┌────────────────────────────────────────────────────────────────────────────────────────────┐
│                                   LocalGarage Daemon                                       │
│                                                                                            │
│   ┌───────────────────────────┐                            ┌───────────────────────────┐   │
│   │    Append-Only Journal    │ ◄─── Single Source ─────── │   Materialized Index DB   │   │
│   │         (journal/)        │      of Logical Truth      │        (index.db)         │   │
│   │  • Segmented log files    │                            │  • Derived SQLite view    │   │
│   │  • Authoritative commits  │ ──── Deterministic Replay ►│  • 100% Disposable        │   │
│   └─────────────┬─────────────┘                            └───────────────────────────┘   │
│                 │                                                                          │
│                 ▼                                                                          │
│   ┌───────────────────────────┐                            ┌───────────────────────────┐   │
│   │   Content Blob Store      │                            │  Background Workers       │   │
│   │         (blobs/)          │                            │  • Cryptographic Scrubber │   │
│   │  • Immutable BLAKE3 chunks│                            │  • Grace-period GC        │   │
│   │  • Deduplicated payloads  │                            │  • Session Staging Sweeper│   │
│   └───────────────────────────┘                            └───────────────────────────┘   │
└────────────────────────────────────────────────────────────────────────────────────────────┘
```

### Where Truth Lives

| Path | Authority | Safe to Delete? | Purpose |
|---|---|---|---|
| `journal/` | **Authoritative Truth** | ❌ **No — loss is fatal** | Immutable append-only log of all logical commits, deletions, and configs. |
| `blobs/` | **Self-Verifying Payloads** | ❌ No | Content-addressed chunk payloads (`/blobs/ab/cd/<hash>`). |
| `index.db` | **Materialized View** | ✅ **Yes — rebuilds on boot** | SQLite fast lookup index. Reconstructed from the journal anytime. |
| `staging/` | **Transient Staging** | ✅ **Yes — swept on boot** | In-flight upload chunks before atomic commit. |

> ### The Delete Test
> Stop the node, delete `index.db` and everything under `staging/`, restart or run `lg rebuild-index` — and you lose **nothing** but uncommitted in-flight uploads.

---

## Workspace Crates

```text
crates/
├── lg-core/        Core storage engine: journal, blobstore, chunker, index, and commit coordinator
├── lg-daemon/      Axum REST API, TLS engine, token authentication, and background workers
├── lg-cli/         The unified `lg` single-binary CLI
├── lg-sdk/         High-performance asynchronous Rust client SDK
├── lg-tui/         Production-safe interactive operator console
└── lg-testkit/     Crash-injection harness, failpoints, and invariant validation suite
```

---

## Installation & Building

Ensure you have Rust (1.80+ recommended) installed:

```bash
git clone https://github.com/your-username/LocalGarage.git
cd LocalGarage

# Build release binary
cargo build --release

# The single binary is located at target/release/lg (or lg.exe on Windows)
```

Run test suite (including crash-injection failpoint tests):
```bash
cargo test --workspace
```

### Operator console (`lg-tui`)

`lg-tui` is a thin authenticated console over the daemon. It keeps one bounded
connection pool, fetches health/metrics/objects concurrently, and moves host
telemetry off the render loop. Host RAM, CPU, and disk values are explicitly
labelled as the machine running the TUI; they are not remote node capacity.

```bash
# Normal production use: platform certificate validation remains enabled.
lg-tui https://storage.local:7700 --token "$LG_TOKEN" --ca-cert ./node-ca.pem

# Development only for a deliberately trusted self-signed endpoint.
lg-tui https://127.0.0.1:7700 --token "$LG_TOKEN" --insecure
```

Use `1`–`5` or `Tab` to switch views, `j/k` to navigate, `/` to filter, `R` to
refresh, and `?` for the complete keymap. The Operations view calls the real
authenticated pack, scrub, GC, and journal-compaction endpoints. Token and P2P
panels copy commands for minting real credentials on the daemon host; they do
not fabricate usable secrets. P2P tickets require HTTPS and certificate
fingerprint pinning.

---

## Quick Start Guide

### One-command local deployment

For a fresh PC, Linux, or Termux deployment, the checked-in launchers build
LocalGarage, create the data directory, initialize the first administrator,
mint a user-scoped administrator token, and start the authenticated daemon:

```bash
# Linux, macOS, or Termux
./start-localgarage.sh

# Or, from GNU Make
make up DATA_DIR=./my-storage
```

On Windows, double-click `start-localgarage.cmd`, or run `make up` from
Git Bash/MSYS2. The generated administrator password and token are printed
once by the launcher; save them securely because they are not written to the
vault. If the vault already exists, startup leaves its administrator password
unchanged and mints a fresh token.

On a PC/Linux host, Bun is used automatically when installed to build and
serve the richer React/Vite dashboard at `http://127.0.0.1:3001`. Termux and
machines without Bun use the embedded low-memory dashboard at the daemon's
`/app` route. The daemon itself remains on `http://127.0.0.1:7700` by default.

Useful deployment overrides:

```bash
LG_ADMIN_PASSWORD_FILE=./admin-password.txt ./start-localgarage.sh
LG_DESKTOP=0 ./start-localgarage.sh       # embedded dashboard only
make up DATA_DIR=./vault BIND_ADDR=127.0.0.1:8800 WEB_PORT=3001
make serve DATA_DIR=./vault              # existing vault, no new token/UI
make up DATA_DIR=./vault BACKUP_ROOT=/mnt/localgarage-backups
make doctor DATA_DIR=./vault JSON=1
```

The password-file option reads only the first line and does not copy it into
the vault. Keep the daemon on loopback when publishing the dashboard through
Cloudflare Tunnel or another reverse proxy. Use `make purge-data
DATA_DIR=./vault CONFIRM=DELETE` only when intentionally removing a vault;
`make clean` removes build artifacts and preserves vault data.

### 1. Initialize Storage Directory
```bash
printf '%s\n' 'use-a-long-local-password' | lg init ./my-storage --admin-username admin --admin-password-stdin
```

### 2. Mint an Authentication Token
```bash
lg user token ./my-storage admin "my-laptop"
# Output: Token: <user-scoped bearer token>
```

For CLI commands that accept a bearer token, `LG_TOKEN` may be exported instead
of putting the token in shell history. For example:

```bash
export LG_TOKEN='<user-scoped-token>'
make drop DATA_DIR=./my-storage ENDPOINT=http://127.0.0.1:7700
```

### 3. Start the Storage Daemon

#### Option A: Plain HTTP (Local development)
```bash
lg serve ./my-storage --bind 127.0.0.1:7700
```

#### Option B: Realtime HTTPS / TLS (Encrypted with Auto-Generated Certificate)
```bash
lg serve ./my-storage --bind 127.0.0.1:7700 --tls
```

### Cloudflare Tunnel for PC deployments

Publish the two loopback services separately when exposing a PC deployment:

```text
dashboard.example.com    -> http://127.0.0.1:3001
storage.example.com      -> http://127.0.0.1:7700
```

Use the built Bun server (`bun run desktop:serve`), keep the daemon bound to
`127.0.0.1`, and keep LocalGarage authentication enabled. The production
profile, cache/rate-limit guidance, and verification checklist are in
[`ops/cloudflared/README.md`](ops/cloudflared/README.md).

---

## CLI Command & Argument Reference

The `lg` single binary provides a complete suite of commands for serving, administering, replicating, and accessing storage nodes.

### 1. Storage Node Administration & Lifecycle

#### `lg init <PATH>`
Initialize a fresh LocalGarage storage directory with a unique cryptographic Node ID
and the first administrator account. Secure bootstrap credentials are required.
* `<PATH>`: Path to the data directory to create.
* `--admin-username <NAME>`: Initial administrator username.
* `--admin-password-stdin`: Read the initial administrator password without exposing it in process arguments.
* `--allow-unsafe-filesystem`: Initialize on FAT32 or exFAT anyway. Without it, `init` refuses those filesystems (no atomic rename-over-existing, no hard links). A network mount (SMB/CIFS, NFS, a mapped drive or UNC share) is always refused: the daemon must own local storage.

#### `lg serve <PATH> [OPTIONS]`
Start the LocalGarage storage daemon (HTTP/HTTPS REST engine and background workers).
* `<PATH>`: Path to the data directory.
* `--bind <SOCKET_ADDR>`: Address to bind the HTTP server to (Default: `127.0.0.1:7700`).
* `--allow-anonymous`: Allow unauthenticated requests without bearer tokens (for testing/setup).
* `--tls`: Enable TLS / HTTPS serving with auto-generated self-signed certificate.
* `--allow-insecure-cookies` allows browser sign-in over plain HTTP on a trusted LAN. Session cookies default to `Secure`, including behind an HTTPS tunnel. Both bootstrap scripts accept `LG_ALLOW_INSECURE_COOKIES=1` for LAN deployments.
* `--auto-remote`: Inspect UPnP/STUN connectivity and print a LAN connection URI. Automatic WAN port mapping is not yet enabled; use an explicit router rule or the documented Cloudflare Tunnel profile.
* **Continuous Follower Mode**:
  * `--follow <URL>`: Primary endpoint URL to replicate from.
  * `--follow-token <TOKEN>`: Bearer authentication token for replication from primary.
  * `--follow-insecure`: Trust primary TLS certificate without CA validation.
  * `--follow-ca-cert <PEM>`: Path to custom CA certificate PEM for primary verification.
* **Synchronous 2-Node Replication (Zero-RPO Primary Mode)**:
  * `--sync-replication-to <FOLLOWER_URL>`: Follower endpoint URL for zero-RPO synchronous 2-node replication.
  * `--sync-token <TOKEN>`: Bearer token for authenticating with synchronous follower.
  * `--sync-insecure`: Trust synchronous follower TLS certificate without CA validation.
  * `--sync-ca-cert <PEM>`: Path to custom CA certificate PEM for synchronous follower.

#### `lg status <PATH>`
Inspect local data directory status, node ID, current LSN, in-flight sessions, and SQLite index health.
* `<PATH>`: Path to the data directory.

#### `lg promote <PATH>`
Promote a follower node to an authoritative primary, permanently recording the role state in the journal.
* `<PATH>`: Path to the data directory.

---

### 2. Storage Optimization & Inode Management

#### `lg pack <PATH> [OPTIONS]`
Consolidate loose small blobs into append-only `.pack` container files to eliminate directory inode exhaustion.
* `<PATH>`: Path to the data directory.
* `--max-size <BYTES>`: Maximum blob size in bytes to include in packs (Default: `262144` = 256 KiB).

#### `lg compact <PATH> [OPTIONS]`
Copy live records forward into fresh segments and reclaim completed old journal segments.
* `<PATH>`: Path to the data directory.
* `--older-than-secs <SECONDS>`: Compact segments older than this many seconds (Default: `86400` = 24h).

#### `lg scrub <PATH>`
Run an immediate cryptographic BLAKE3 integrity check across all stored chunk payloads.
* `<PATH>`: Path to the data directory.

#### `lg gc <PATH> [--apply]`
Report the unreferenced chunks past their grace period (30 days) that a collection would remove. Nothing is removed unless `--apply` is given.
* `<PATH>`: Path to the data directory.
* `--apply`: Collect what the preview reports.

A running daemon also collects on its own every hour, with the same 30-day grace period.

#### `lg rebuild-index <PATH>`
Rebuild `index.db` from scratch by replaying the append-only journal from LSN 0.
* `<PATH>`: Path to the data directory.

---

### 3. Virtual Filesystem & Client Data Operations

#### `lg mount <ENDPOINT> <MOUNT_PATH> [OPTIONS]`
Mount a remote LocalGarage endpoint as a virtual filesystem for streaming reads and atomic writes.
The client starts a private loopback WebDAV bridge. Windows drive mapping uses
a generated mount password automatically. For a manual mount, enter the
username and password printed by `lg mount` when the WebDAV client prompts.
The password expires when the bridge stops.
* `<ENDPOINT>`: Remote endpoint URL (e.g. `http://127.0.0.1:7700` or `https://...`).
* `<MOUNT_PATH>`: Local mount directory path or drive letter (e.g. `./mnt` or `Z:`).
* `--token <TOKEN>`: Bearer authentication token.
* `--read-only`: Mount in read-only mode.
* `--insecure`: Trust self-signed TLS certificates without validation.
* `--ca-cert <PEM>`: Path to custom CA certificate PEM file.

#### `lg put <ENDPOINT> <NAME> <FILE> [OPTIONS]`
Upload a file to a LocalGarage node.
* `<ENDPOINT>`: Remote endpoint URL.
* `<NAME>`: Object name on the node (e.g. `models/llama.bin` or `data/archive.tar`).
* `<FILE>`: Path to local file to upload.
* `--token <TOKEN>`, `--insecure`, `--ca-cert <PEM>`: Authentication and TLS options.

#### `lg get <ENDPOINT> <NAME> <OUT> [OPTIONS]`
Download an object from a LocalGarage node with verified BLAKE3 checksums.
* `<ENDPOINT>`: Remote endpoint URL.
* `<NAME>`: Object name on the node.
* `<OUT>`: Local destination file path.
* `--token <TOKEN>`, `--insecure`, `--ca-cert <PEM>`: Authentication and TLS options.

#### `lg list <ENDPOINT> [OPTIONS]` *(Alias: `lg ls`)*
List objects stored on a LocalGarage node.
* `<ENDPOINT>`: Remote endpoint URL.
* `--prefix <PREFIX>`: Prefix filter (Default: `""`).
* `--token <TOKEN>`, `--insecure`, `--ca-cert <PEM>`: Authentication and TLS options.

#### `lg delete <ENDPOINT> <NAME> [OPTIONS]`
Tombstone an object from a LocalGarage node.
* `<ENDPOINT>`: Remote endpoint URL.
* `<NAME>`: Object name on the node.
* `--token <TOKEN>`, `--insecure`, `--ca-cert <PEM>`: Authentication and TLS options.

#### `lg health <ENDPOINT> [OPTIONS]` / `lg metrics <ENDPOINT> [OPTIONS]`
Query node health and uptime or fetch Prometheus metrics counters.
* `<ENDPOINT>`: Remote endpoint URL.
* `--insecure`, `--ca-cert <PEM>`: TLS options.

---

### 4. WAN Peer-to-Peer (P2P) Replication & Discovery

#### `lg p2p ticket <PATH> [OPTIONS]`
Generate a portable WAN P2P ticket (`lg-ticket://<base64>`) containing HTTPS endpoints and the TLS certificate fingerprint used for pinning.
* `<PATH>`: Path to the data directory.
* `--endpoint <URL>`: Override public endpoint URL (defaults to auto-discovering STUN public IP).
* `--token <TOKEN>`: Optional replication bearer token to embed in ticket.

#### `lg p2p sync <PATH> <TICKET>`
Replicate and synchronize directly from a remote peer over the internet using its ticket string.
* `<PATH>`: Path to the local data directory.
* `<TICKET>`: Connection ticket string (`lg-ticket://...`).

#### `lg discover [OPTIONS]`
Scan the local subnet (LAN) for advertising LocalGarage nodes using UDP broadcast beacons.
* `--timeout <SECONDS>`: Timeout in seconds to listen for node discovery beacons (Default: `2`).

---

### 5. Security, Tokens & Service Supervision

#### `lg token mint <PATH> <LABEL>`
Mint a new bearer authentication token and journal its SHA-256 hash.
* `<PATH>`: Path to the data directory.
* `<LABEL>`: Human-readable label for the token (e.g. `laptop-backup`).

#### `lg token list <PATH>`
List active token labels configured in the storage directory.
* `<PATH>`: Path to the data directory.

#### `lg tls fingerprint <PATH>`
Display or generate the SHA-256 certificate fingerprint of the node.
* `<PATH>`: Path to the data directory.

#### `lg service generate <PATH> [OPTIONS]`
Generate an OS background service supervisor configuration.
* `<PATH>`: Path to the data directory.
* `--bind <SOCKET_ADDR>`: Bind address (Default: `127.0.0.1:7700`).
* `--tls`: Enable TLS in the service definition.
* `--target <TARGET>`: `systemd` (Linux), `launchd` (macOS), or `windows` (Default: `systemd`).

---

## Multi-user web library

LocalGarage v0.7 uses local accounts with journaled Argon2id password
verifiers. Account creation is administrator-only; there is no external
identity provider or public registration flow.

Initialize a fresh multi-user vault with an administrator:

```powershell
"use-a-long-local-password" | lg init .\my-storage --admin-username admin --admin-password-stdin
lg user create .\my-storage alice --password-stdin --quota 53687091200
lg user token .\my-storage alice laptop
lg user disable .\my-storage alice
lg user reset-password .\my-storage alice --password-stdin
lg user delete .\my-storage alice
lg serve .\my-storage
```

Open the embedded library at `http://127.0.0.1:7700/app`. The library
keeps Photos, Videos, Documents, Audio, Archives, and other files as filtered
views over the same globally deduplicated object store. User-visible names are
relative to the authenticated account; internal account prefixes are never
exposed.

Administrators can also provision users from the dashboard. A dashboard-created
account receives a generated one-time password that is displayed only in the
creation response. The first browser login is limited to `POST
/v1/auth/password`; protected library routes remain unavailable until the user
chooses a permanent password. The Admin panel displays logical plaintext usage
and lets administrators edit or clear each user quota without changing the
shared physical deduplicated store. An unlimited administrator quota means
unlimited logical allocation, not infinite disk: the dashboard also reports
the hosting device's physical capacity, used space, free space, and aggregate
logical usage across every user library. Members only receive their own quota
and usage values; node-wide capacity and aggregate usage are admin-only fields
in the authenticated account response.

The API supports server-side filtering without downloading the full library:

```text
GET /v1/objects?kind=photo&q=vacation&limit=120
GET /v1/thumbnails/<object-name>
POST /v1/auth/login
GET /v1/auth/me
GET /v1/admin/users
```

Photos receive bounded WebP thumbnails on demand. Videos use native browser
range playback; LocalGarage does not bundle ffmpeg or a video transcoder.

For frontend development:

```powershell
cd web
bun install
bun run typecheck
bun run build
```

The daemon embeds a lightweight Preact client with shadcn-style design tokens
at `/app`; this is the universal low-memory UI for Termux, mobile browsers,
and offline single-binary deployments. PC deployments can explicitly select
the enhanced React desktop client, built with Vite and served by Bun, while
keeping the same API and security model:

```powershell
cd web
$env:LG_DAEMON_URL = "http://127.0.0.1:7700"
bun run desktop:dev
```

For production PC serving, use `bun run desktop:build` followed by
`bun run desktop:serve`. Vite is a build/development tool; Bun serves the
compiled desktop files. Tailwind, CDN assets, and a JavaScript runtime are not
required by the Rust daemon or its embedded fallback.

`bun run dev` starts the local Bun development proxy. Set
`LG_DAEMON_URL=http://127.0.0.1:7700` (or `PORT=3000`) to target another node.

The production bundle is embedded in `lgd`, so Termux and offline
deployments do not need Bun or Node at runtime.

## Rust Client SDK (`lg-sdk`)

Add `lg-sdk` to your `Cargo.toml`:

```toml
[dependencies]
lg-sdk = { path = "../crates/lg-sdk" } # Or crates.io when published
tokio = { version = "1", features = ["full"] }
```

### Example Usage:

```rust
use lg_sdk::Client;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Connect to TLS daemon with self-signed certificate or token
    let client = Client::danger_insecure_tls("https://127.0.0.1:7700", Some("YOUR_TOKEN".into()))?;

    // 1. Upload an object
    let payload = b"Hello, LocalGarage!";
    let meta = client.put("docs/hello.txt", &payload[..]).await?;
    println!("Uploaded {} (version {}, LSN {})", meta.name, meta.version, meta.lsn);

    // 2. HTTP Range Read (fetch first 5 bytes)
    let partial = client.get_range("docs/hello.txt", 0, Some(4)).await?;
    assert_eq!(partial, b"Hello");

    // 3. Download full object
    let downloaded = client.get("docs/hello.txt").await?;
    println!("Downloaded: {}", String::from_utf8_lossy(&downloaded));

    // 4. Delete object
    client.delete("docs/hello.txt").await?;
    Ok(())
}
```

---

## REST API Reference

All requests accept `Authorization: Bearer <TOKEN>` header unless `--allow-anonymous` is enabled on the server.

### Objects
* `PUT /v1/objects/{*name}` — Upload binary payload. Returns `201 Created` with JSON metadata (`size`, `content_hash`, `version`, `lsn`, `deduplicated`). Supports an optional `x-lg-idempotency-key` header: a write re-sent with the same key returns the first result (`deduplicated: true`) instead of a second version. The Rust, Python, and TypeScript SDKs send a generated key on every buffered put.
* `GET /v1/objects/{*name}` — Stream object payload. Supports `Range: bytes=start-end` returning `206 Partial Content`.
* `HEAD /v1/objects/{*name}` — Retrieve metadata headers (`Content-Length`, `ETag`, `X-Lg-Version`, `X-Lg-Object-Id`, `X-Lg-Lsn`) without reading body.
* `DELETE /v1/objects/{*name}` — Tombstone object. Returns `204 No Content`.
* `GET /v1/objects?prefix=&after=&limit=` — List live object names.

### Errors and retries
Failures are JSON: `{"error": "<message>", "kind": "<stable slug>"}`. Branch on `kind`, not on the message.

* `503 index_behind` — the write **is committed**: the journal took it, but the index did not, so the node cannot show it yet. The body adds `"committed": true` and `"durable_through_lsn"`, with `Retry-After: 1`. The node replays the write into its index on its next write or restart. Re-send it with the same idempotency key to get its result; never treat it as lost.
* `503 index_stale` — nothing was committed: the index is behind the journal and could not catch up. `Retry-After: 1`; retry the same request.
* `503 upload_raced` — nothing was committed: a staged chunk moved during the upload. Retry immediately.
* `409 maintenance_deferred`, `429 rate_limited` (with `Retry-After`), `413 too_large`, `507 out_of_space` — refused, nothing committed.

The SDKs re-send buffered puts after `index_behind`, `index_stale`, and `upload_raced` with the same key, up to three times. A delete or upload-session commit answered `index_behind` is durable too, but is not re-sent: repeating it would answer `404`.

### Resumable Upload Sessions
* `POST /v1/uploads/sessions` — Open upload session: `{"name": "dataset.tar"}`.
* `PUT /v1/uploads/sessions/{id}/chunks/{seq}` — Stage an ordered chunk.
* `GET /v1/uploads/sessions/{id}` — Query staged chunks and byte count.
* `POST /v1/uploads/sessions/{id}/commit` — Commit session atomically into a durable object.
* `DELETE /v1/uploads/sessions/{id}` — Abort session and purge staged chunks.

### System & Diagnostics
* `GET /v1/health` — Node health status, uptime, next LSN, and in-flight upload counts.
* `GET /v1/metrics` — Prometheus-compatible low-cardinality counters and gauges for requests, auth, replay, scrub, maintenance, backups, quotas, capacity, sessions, and replication.
* `GET /v1/system/diagnostics` — Admin-only sanitized journal/index, payload, quota, capacity, session, replication, and durability snapshot.
* `POST /v1/system/backups` / `GET /v1/system/backups/{job_id}` — Admin-only asynchronous verified backup job and status.
* `GET /v1/admin/audit?after=&limit=` — Admin-only keyset security-event history, capped at 200 entries.
* `POST /v1/system/pack` — Administrator-only packfile maintenance on a writable node.
* `POST /v1/system/scrub` — Administrator-only read-only CRC/BLAKE3 verification for loose and packed blobs.
* `POST /v1/system/gc` — Administrator-only garbage collection on a writable node. A bare request is a preview (`"dry_run": true`) that reports what would be removed; send `{"apply": true}` to collect.
* `POST /v1/system/compact` — Administrator-only journal copy-forward compaction on a writable node.

Verified backup and recovery commands:

```text
lg serve <DATA_DIR> --backup-root <BACKUP_ROOT>
lg backup start <ENDPOINT> <NAME> --token <ADMIN_TOKEN>
lg backup status <ENDPOINT> <JOB_ID> --token <ADMIN_TOKEN>
lg backup verify <BUNDLE_DIR>
lg restore <BUNDLE_DIR> <EMPTY_TARGET_DIR>
lg doctor <DATA_DIR> [--json]
lg audit <ENDPOINT> --token <ADMIN_TOKEN>
```

Restore is new-target-only. It verifies the complete manifest and all file
hashes, rebuilds SQLite from the journal, and runs a full scrub before success.
It never treats an incomplete temporary bundle as restorable.

---

## Testing & Durability Guarantees

LocalGarage includes a dedicated crash-injection test harness (`lg-testkit`) verifying recovery across failpoints:

```bash
# Run all workspace tests
cargo test --workspace

# Run crash-injection failpoint suite
cargo test -p lg-testkit --release

# Nightly/release-only extended deterministic restart soak
cargo test -p lg-testkit --release --test crash -- --ignored --nocapture
```

Run the local end-to-end PowerShell smoke test (Windows/PowerShell 7):

```powershell
.\e2e-smoke.ps1
```

It creates isolated nodes, starts real daemons, tests CRUD, resumable uploads,
encryption, Drop quota accounting, maintenance routes, replication, TLS/P2P,
index rebuild, and offline maintenance. Test data is removed on success and
preserved on failure; use `-KeepData` to preserve a successful run or
`-CleanupPath <PATH>` to remove a preserved run.

### Verified Invariants:
1. **The commit point is the journal fsync**: Nothing acknowledges success until the commit record is durable on disk.
2. **Data before metadata**: Chunks are sealed and linked in `blobs/` before the journal commit referencing them is appended.
3. **No torn objects**: Sudden power loss or process kill during writes never produces corrupt or partial objects.
4. **Idempotent replay**: Scans and index updates reproduce the exact same state every single time.

---

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT) at your option.
