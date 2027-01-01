# LocalGarage (`lg`) — v0.12.0

[![Rust](https://img.shields.io/badge/rust-stable-brightgreen.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](LICENSE)
[![Release](https://img.shields.io/badge/version-v0.12.0-blue.svg)](https://github.com/jatin711-debug/LocalGarage/releases)

> **A durable, content-addressed storage engine and private cloud in a single binary.**  
> Turn any ordinary machine — Linux box, Windows PC, macOS, NAS, Raspberry Pi, or Android phone (Termux) — into a bitrot-proof, verifiable, searchable storage node for your LAN and personal devices.

> ⚠️ **Not 1.0 yet.** Commands and the API can still change between 0.x releases; [COMPATIBILITY.md](docs/COMPATIBILITY.md) says what will stay the same from 1.0 on, and that your vault stays readable. LocalGarage is tested hard against crashes, power cuts and corruption, but one node is never a backup. Keep a separate copy of anything you cannot replace, and read [SECURITY.md](SECURITY.md) before exposing a node to the internet.

> 🧪 **Experimental** means what it says: useful, off unless you turn it on, less tested, and free to change or go away. It covers search by meaning, people in photos, a second node, and mounting as a folder. [The full list](docs/COMPATIBILITY.md#experimental).

> 📚 **New here?** Explore the [architecture guide](docs/ARCHITECTURE.md), the [documentation index](docs/README.md), and the locked [system design](DESIGN.md).

---

## What Is LocalGarage?

Most self-hosted storage forces an awkward tradeoff: either heavy S3-compatible clusters with external databases and Docker stacks, or plain SMB/NFS shares with no immutability, no deduplication, and silent bitrot.

**LocalGarage** gives you a single ~15 MiB Rust binary with **zero external runtime dependencies**, built around one non-negotiable priority order:

> **Correctness first → Simplicity second → Performance third.**

Every file is split into content-addressed **BLAKE3** chunks, committed through an **append-only journal** (`fsync` is the sole commit point), and indexed in a **100% disposable SQLite view**. Delete the database at any time and LocalGarage rebuilds your entire library deterministically from the journal without losing a single acknowledged byte.

---

## Real-World Use Cases

| Use Case | How LocalGarage Helps |
|---|---|
| **Private Family & Personal Cloud** | Multi-user local accounts (Argon2id), per-user logical quotas, on-demand photo thumbnails, full-resolution lightbox viewer, native HTTP Range video streaming, and a 30-day Trash bin. |
| **Local AI Semantic Search & Smart Filters** (experimental) | Connect an optional HTTP embedder such as [`google/embeddinggemma-2`](https://huggingface.co/google/embeddinggemma-2) (via Ollama or any OpenAI-compatible `/v1/embeddings` endpoint) to search photos and documents by meaning (*"dog"*, *"receipts"*, *"passport"*, *"sunset"*) — even when files have opaque names like `IMG_4821.jpg` — plus one-click Smart Filter Chips. |
| **Photos on the Day You Took Them** | The timeline runs newest first across the whole library, using the date saved by the camera in JPEG, PNG and WebP photos. Works without any extra server; other files, and photos in encrypted vaults, use the upload date. |
| **Find People in Your Photos** (experimental) | Name a face once and see every photo that person is in. Faces are found by an optional server you run yourself, and names stay private to each account. |
| **Bitrot-Proof Homelab / Pi / Termux NAS** | Runs comfortably on Raspberry Pis and Android/Termux. Every read is BLAKE3-verified *before* a single byte reaches the client; background scrubbers detect disk corruption and packfiles prevent inode exhaustion on millions of small files. |
| **Verified Backups** | `lg backup` copies a running vault and compares every file with its hash. Overwritten and deleted files stay for 30 days. |
| **A Second Node** (experimental) | Mirror a node to another one, asynchronously or before each write is acknowledged, in your network or across the internet with TLS-pinned `lg-ticket://` tickets. |
| **Encrypted Vaults & Scoped Drop Links** | Optional encryption of file contents on the disk (ChaCha20-Poly1305; names, sizes and hashes stay readable), shareable capped Drop upload links for receiving files safely, and mounting as a folder on your desktop (`lg mount`, experimental). |
| **Developer, Dataset & ML Artifact Store** | HTTP/2 + Range reads (`206 Partial Content`), idempotent retries, resumable multi-gigabyte uploads, and official **Rust**, **Python** (stdlib-only), and **TypeScript** SDKs. |

---

## How LocalGarage Compares

| Capability | Plain SMB / NFS | Self-Hosted S3 Clones | LocalGarage (`lg`) |
|---|---|---|---|
| Deployment footprint | OS daemon + config | Heavy runtime / Docker | **Single binary, one folder** |
| End-to-end integrity | None (silent bitrot) | Partial / optional | **Mandatory BLAKE3 on every read + scrubber** |
| Crash safety & rebuild | Filesystem-only | Metadata DB critical | **Journal fsync commit point; `index.db` 100% disposable** |
| Global deduplication | Usually none | Rare | **Automatic 4 MiB chunk-level dedup** |
| Built-in Web UI & TUI | None | Admin console only | **Embedded Preact `/app` + React Desktop + `lg-tui`** |
| People in photos | None | None | **Optional face server; names journaled, matches rebuildable** |
| Semantic Search (AI) | None | External pipeline | **Optional HTTP embedder sidecar (`embeddinggemma-2`)** |

---

## Core Architecture & Guarantees

```text
                       ┌───────────────────────────────────────────────┐
                       │             CLIENTS & INTERFACES              │
                       │  Web UI (/app & Desktop) │ TUI │ CLI │ WebDAV │
                       │         Rust / Python / TypeScript SDKs       │
                       └───────────────────────┬───────────────────────┘
                                               │ HTTP/2 + TLS (Axum)
                                               ▼
┌────────────────────────────────────────────────────────────────────────────────────────┐
│                                 LocalGarage Daemon                                     │
│                                                                                        │
│  ┌────────────────────────────┐                  ┌──────────────────────────────────┐  │
│  │    Append-Only Journal     │ ◄── Authoritative│     Derived SQLite Index         │  │
│  │         (journal/)         │     Source of    │           (index.db)             │  │
│  │  • Segmented WAL frames    │       Truth      │  • Fast listing, quotas, trash   │  │
│  │  • Commit point = fsync()  │ ─── Replay ────► │  • Derived embeddings & tags     │  │
│  └─────────────┬──────────────┘                  │  • 100% disposable & rebuildable │  │
│                │                                 └────────────────┬─────────────────┘  │
│                ▼                                                  │ optional HTTP      │
│  ┌────────────────────────────┐   ┌────────────────────────────┐  ▼                    │
│  │   Content Blob Store       │   │     Background Workers     │ ┌──────────────────┐  │
│  │   (blobs/ + packs/)        │   │  • BLAKE3 Scrubber         │ │ External Embedder│  │
│  │  • Immutable BLAKE3 chunks │   │  • Grace-period GC & Pack  │ │ (Ollama / OpenAI │  │
│  │  • Deduplicated payloads   │   │  • Semantic Indexer        │ │ embeddinggemma-2)│  │
│  └────────────────────────────┘   └────────────────────────────┘ └──────────────────┘  │
└────────────────────────────────────────────────────────────────────────────────────────┘
```

### Where Truth Lives

| Path | Authority | Safe to Delete? | Purpose |
|---|---|---|---|
| `journal/` | **Authoritative Truth** | ❌ **No — loss is fatal** | Append-only logical history of commits, deletes, accounts, quotas, and config. |
| `blobs/` | **Self-Verifying Payloads** | ❌ No | Immutable BLAKE3 loose chunks and `.pack` containers. |
| `index.db` | **Derived View** | ✅ **Yes — rebuilds on boot** | SQLite read index, upload sessions, and optional semantic embeddings/tags. |
| `staging/` | **Transient** | ✅ **Yes — swept on boot** | Uncommitted in-flight upload chunks. |

> ### The Delete Test
> Stop the node, delete `index.db` (and `-wal`/`-shm`) plus everything under `staging/`, then restart or run `lg rebuild-index` — you lose **nothing** except uncommitted in-flight uploads.

### Verified Hard Invariants
1. **The commit point is the journal `fsync`.** No client receives success before the commit record is durable.
2. **Data before metadata.** Every referenced chunk is sealed and durable in `blobs/` before its journal record is appended.
3. **Never stream unverified bytes.** Chunks are verified against their BLAKE3 hash before reaching the client; corruption returns an error, never bad bytes.
4. **Idempotent replay.** Applying a record and advancing `last_applied_lsn` occur in the same SQLite transaction.
5. **Tombstone + grace-period GC.** Deletes never unlink chunks in the same transaction; concurrent references resurrect tombstoned chunks atomically.

---

## Quick Start

### Option 1: Download

Get the file for your system from the [releases page](https://github.com/jatin711-debug/LocalGarage/releases/latest): Linux (x86-64, and ARM64 such as a Raspberry Pi with a 64-bit system), Windows or macOS. Unpack it, and in that folder:

```bash
printf '%s\n' 'use-a-long-local-password' | ./lg init ./my-storage --admin-username admin --admin-password-stdin
./lg serve ./my-storage
```

Open **`http://127.0.0.1:7700/app`** and sign in as `admin`. To start it with your computer, see what `lg service generate ./my-storage` prints.

[UPGRADING.md](docs/UPGRADING.md) explains how to check a download, update, and go back.

### Option 2: One Command, from Source

On Linux, macOS, or Android/Termux:
```bash
git clone https://github.com/jatin711-debug/LocalGarage.git
cd LocalGarage
./start-localgarage.sh
# Or with GNU Make:
make up DATA_DIR=./my-storage
```

On Windows, double-click `start-localgarage.cmd` or run `make up` from Git Bash/MSYS2.

The launcher builds LocalGarage, initializes the vault and first administrator, prints the one-time password and user-scoped token, starts the daemon on `http://127.0.0.1:7700`, and automatically serves the enhanced React Desktop dashboard on `http://127.0.0.1:3001` when Bun is installed (or falls back to the zero-dependency embedded Preact dashboard at `http://127.0.0.1:7700/app`).

Useful deployment overrides:
```bash
LG_ADMIN_PASSWORD_FILE=./admin-password.txt ./start-localgarage.sh
LG_DESKTOP=0 ./start-localgarage.sh       # embedded /app dashboard only
make up DATA_DIR=./vault BIND_ADDR=127.0.0.1:8800 WEB_PORT=3001
make serve DATA_DIR=./vault              # start existing vault only
make up DATA_DIR=./vault BACKUP_ROOT=/mnt/localgarage-backups
make doctor DATA_DIR=./vault JSON=1
```

### Option 3: Step by Step, from Source

Build from source (Rust 1.89+):
```bash
cargo build --release
# Single binary at target/release/lg (or target/release/lg.exe on Windows)
```

1. **Initialize a vault with an administrator account:**
   ```bash
   printf '%s\n' 'use-a-long-local-password' | lg init ./my-storage --admin-username admin --admin-password-stdin
   ```
2. **Mint a user-scoped bearer token:**
   ```bash
   lg user token ./my-storage admin "my-laptop"
   export LG_TOKEN='<printed-token>'
   ```
3. **Start the daemon (HTTP or auto-TLS HTTPS):**
   ```bash
   # Plain HTTP on loopback
   lg serve ./my-storage --bind 127.0.0.1:7700

   # HTTPS / HTTP2 with auto-generated local X.509 certificate
   lg serve ./my-storage --bind 127.0.0.1:7700 --tls
   ```

Open **`http://127.0.0.1:7700/app`** in your browser to sign in.

---

## Semantic Search (experimental, `google/embeddinggemma-2`)

LocalGarage keeps its single binary tiny and dependency-free by delegating embeddings to an **optional external HTTP embedder** — designed for multimodal models like [`google/embeddinggemma-2`](https://huggingface.co/google/embeddinggemma-2) running locally via Ollama, llama.cpp, vLLM, or any OpenAI-compatible `/v1/embeddings` server.

### How It Works
- **Zero weight when disabled:** If `--embedder-url` is omitted, no ML code runs, no vectors are stored, and search behaves as fast lexical search.
- **100% derived & Delete-Test safe:** Vectors (`object_embeddings`) and zero-shot tags (`object_tags`) live exclusively in `index.db` — never in `journal/`. Deleting `index.db` simply rebuilds embeddings lazily in the background.
- **What is searchable by meaning:** JPEG, PNG and WebP photos (up to 20 MiB) and text/code files. Other types, including PDF, Office documents, HEIC, audio and video, are found by filename only.
- **Content-addressed dedup + strict owner isolation:** Embeddings are keyed by `(content_hash, model, dim)`, while every query filters strictly against the authenticated user's live objects before scoring.
- **Encrypted vault safety:** On vaults with at-rest encryption enabled, semantic indexing is **blocked by default** so plaintext-derived vectors are never persisted in `index.db` unless you explicitly opt in with `--embedder-allow-encrypted`.
- **Matryoshka dimensions & Smart Filter Chips:** Supports truncating and L2-normalizing embeddings to `128`, `256` (default — ~1 KiB per object), `512`, or `768` dimensions, and automatically assigns zero-shot smart tags (`documents`, `receipts`, `pets`, `people`, `screenshots`, `nature`, `food`, `vehicles`, `code`).

### Enable Semantic Search

**With the bundled model server (search and faces, no accounts or keys needed):**
```bash
sh ai/setup.sh --serve        # Linux and macOS
```
```powershell
powershell -ExecutionPolicy Bypass -File ai\setup.ps1 -Serve
```
The script installs a private Python environment, downloads the models, checks every file against a pinned checksum, tests the models on your GPU (or CPU) and starts the server. In another terminal, point LocalGarage at it:
```bash
lg serve ./my-storage \
  --embedder-url http://127.0.0.1:8081/v1/embeddings --embedder-model google/embeddinggemma-2 --embedder-dim 256 \
  --faces-url http://127.0.0.1:8081/v1/faces
```
See [ai/README.md](ai/README.md) for sizes, options and running it on a separate GPU machine.

**With Ollama (local):**
```bash
lg serve ./my-storage \
  --bind 127.0.0.1:7700 \
  --embedder-url http://127.0.0.1:11434 \
  --embedder-model embeddinggemma-2 \
  --embedder-dim 256
```

**With an OpenAI-compatible `/v1/embeddings` server (or via env vars):**
```bash
export LG_EMBEDDER_URL="http://127.0.0.1:8080/v1/embeddings"
export LG_EMBEDDER_MODEL="google/embeddinggemma-2"
export LG_EMBEDDER_DIM="256"
# Optional: export LG_EMBEDDER_API_KEY="sk-..."
lg serve ./my-storage --bind 127.0.0.1:7700
```

Once enabled:
- Both the embedded `/app` UI and React Desktop UI automatically show the **AI Hybrid / Semantic / Name** mode toggle, **Smart Filter Chips**, live indexing progress badge, match percentage badges, and an admin **Reindex AI** button.
- Query via REST:
  ```text
  GET  /v1/objects?q=dog+on+grass&mode=hybrid&limit=60
  GET  /v1/objects?tag=receipts&kind=photo
  GET  /v1/search/status
  POST /v1/search/reindex          # Admin only
  ```
- If the embedder goes offline, queries gracefully fall back to lexical search without errors.

### People (experimental)

Pass `--faces-url` to have an external face server find the faces in JPEG, PNG and WebP photos. Name one face and LocalGarage recognizes that person in your other photos. In either dashboard, open a photo and choose a face under it to name it; **People** in the menu then lists everyone, and choosing someone shows only their photos, which you can search as usual.

```text
GET    /v1/faces/objects/{name}      # face boxes, and who each one is
POST   /v1/people                    # {"name", "photo", "box"}: name a face
GET    /v1/people                    # your people with their photo counts
GET    /v1/objects?person={id}       # the photos someone is in
PATCH  /v1/people/{id}               # {"name"}: rename
DELETE /v1/people/{id}
POST   /v1/people/{id}/confirm       # {"photo", "box"}: this is them
POST   /v1/people/{id}/reject        # {"photo", "box"}: this is not them
```

- **Off by default**, and blocked on encrypted vaults unless you pass `--faces-allow-encrypted`.
- **Private to each account:** nobody else sees your people, not even for a photo you both have.
- **Names are safe, the rest rebuilds:** names and corrections are journaled like your files. Face boxes, vectors and matches live in `index.db` only. Each distinct photo is scanned once, and face data is pruned hourly once its photo is no longer live.
- **Server contract:** `POST {"model", "image": "data:image/jpeg;base64,..."}` returns `{"faces": [{"box": [x, y, w, h], "score", "embedding": [...]}]}`, with boxes as fractions of the image. See [DESIGN.md](DESIGN.md) ("People: Faces in Photos").

---

## Multi-User Web Dashboards & Cloudflare Tunnel

LocalGarage ships two dashboards sharing the exact same REST API and security boundaries:

1. **Embedded Preact Dashboard (`/app`)** — Compiled into the Rust binary (~73 KiB JS / ~25 KiB CSS), with the same look as the desktop dashboard. Runs anywhere (Termux, Raspberry Pi, mobile browsers, air-gapped LANs) with zero JavaScript runtime required.
2. **React Desktop Dashboard (`web/desktop`)** — Enhanced desktop experience built with Vite and served by Bun (`bun run desktop:serve`) or Deno (`web/desktop-server.deno.ts`).

Key UX highlights in both clients:
- Instant `/` search focus, `⌘K` / `Ctrl+K` command palette (desktop), and clear filters.
- Full-resolution photo lightbox with `←` / `→` / `Esc` keyboard navigation and item counter.
- **People** view: name a face in a photo, filter the library to one person, and correct wrong guesses.
- Fast uploads: 1-RTT direct `PUT` for files ≤4 MiB, 3-way concurrent chunk staging for larger files, flicker-free drag-and-drop overlay, and 4-way concurrent bulk Trash actions.
- Admin panel for one-time-password user provisioning, logical quotas, real daemon diagnostics, and AI reindexing.

### Frontend Development & Production Serving
```bash
cd web
bun install            # use Bun 1.4.0: CI checks that the embedded build matches byte for byte
bun run typecheck
bun run build          # rebuilds embedded crates/lg-daemon/src/web-dist/
bun run desktop:build  # builds web/desktop-dist/
bun run bundle:check   # enforces strict JS/CSS size budgets
LG_DAEMON_URL=http://127.0.0.1:7700 bun run desktop:serve
```

### Cloudflare Tunnel (Loopback-Only Origins)
Keep both services bound strictly to `127.0.0.1` and publish separately:
```text
dashboard.example.com -> http://127.0.0.1:3001  (bun run desktop:serve)
storage.example.com   -> http://127.0.0.1:7700  (lg serve)
```
See [`ops/cloudflared/README.md`](ops/cloudflared/README.md) for the cache-bypass (`/v1/*`) and security checklist.

---

## Workspace Crates & SDKs

```text
crates/
├── lg-core/        Storage engine: journal, blob/pack store, chunker, crypto, SQLite index
├── lg-daemon/      HTTP/2 + TLS Axum API, auth, semantic search client, background workers
├── lg-cli/         Unified `lg` single-binary CLI
├── lg-sdk/         Async Rust client SDK, VFS cache, and loopback WebDAV bridge
├── lg-tui/         Interactive Ratatui operator console (`lg-tui`)
└── lg-testkit/     Crash-injection harness, failpoints, and invariant verifier

sdk/
├── python/         Zero-dependency Python 3 client (pooled Keep-Alive HTTP, streaming, retries)
└── typescript/     Typed browser/Bun/Node client (AbortSignal, streaming, resumable uploads)

ai/                 Optional local model server for search and faces, with setup scripts
web/                Embedded Preact client (`src/`) + React Desktop client (`desktop/`)
```

---

## Operator Console (`lg-tui`)

`lg-tui` is a thin, authenticated terminal dashboard with live health, metrics, object explorer, and real maintenance controls (pack, scrub, GC, journal compact):

```bash
# Production TLS validation enabled by default
lg-tui https://storage.local:7700 --token "$LG_TOKEN" --ca-cert ./node-ca.pem

# Local development against a self-signed node
lg-tui https://127.0.0.1:7700 --token "$LG_TOKEN" --insecure
```

Shortcuts: `1`–`5` or `Tab` to switch views, `j/k` to move, `/` to filter, `R` to refresh, `?` for keymap.

---

## CLI Command Reference

### Node Lifecycle & Serving
- `lg init <PATH> [--admin-username <USER>] [--admin-password-stdin] [--allow-unsafe-filesystem]` — Initialize a vault (refuses network mounts and, unless opted in, FAT32/exFAT).
- `lg serve <PATH> [OPTIONS]` — Start the HTTP/2 + optional TLS daemon:
  - `--bind <ADDR>` (default `127.0.0.1:7700`), `--tls`, `--allow-insecure-cookies`, `--allow-anonymous`, `--backup-root <DIR>`, `--auto-remote`
  - **Integrity scrub**: `--scrub-interval-hours <N>` (default 168, `0` = off), `--scrub-rate <MB/s>` (default 10, `0` = unlimited)
  - **Encryption**: `--passphrase <STR>` / `LG_PASSPHRASE`, `--key-file <FILE>` / `LG_KEY_FILE` (64 hex digits, a passphrase, or 32 raw bytes), or `LG_ENCRYPTION_KEY`. Once a vault is encrypted, the daemon refuses to start with a different key or with none
  - **Semantic Search** (experimental): `--embedder-url <URL>` / `LG_EMBEDDER_URL`, `--embedder-model <MODEL>` / `LG_EMBEDDER_MODEL`, `--embedder-dim <128|256|512|768>` / `LG_EMBEDDER_DIM`, `--embedder-api-key <KEY>` / `LG_EMBEDDER_API_KEY`, `--embedder-allow-encrypted`
  - **People** (experimental): `--faces-url <URL>` / `LG_FACES_URL`, `--faces-model <MODEL>` / `LG_FACES_MODEL`, `--faces-match-threshold <0-1>` / `LG_FACES_MATCH_THRESHOLD`, `--faces-api-key <KEY>` / `LG_FACES_API_KEY`, `--faces-allow-encrypted`
  - **A second node, as a copy** (experimental): `--follow <URL> --follow-token <TOKEN> [--follow-ca-cert <PEM> | --follow-insecure]`
  - **A second node, before each write is acknowledged** (experimental): `--sync-replication-to <URL> --sync-token <TOKEN>` (primary) and `--accept-sync-replication` (follower)
- `lg status <PATH>` / `lg doctor <PATH> [--json]` — Inspect node health, LSN, index cursor, and payload integrity.
- `lg promote <PATH>` — Promote a follower node to an independent writable primary (experimental).

### Maintenance, Backup & Recovery
- `lg pack <PATH> [--max-size <BYTES>]` — Pack small loose blobs (default ≤256 KiB) into `.pack` containers.
- `lg scrub <PATH>` — Cryptographic BLAKE3 + CRC32C check across all loose, packed, and inline payloads, and the closed journal segments.
- `lg versions list|restore|purge <URL> <NAME> [NUMBER]` — See what a file contained before it was overwritten, and bring it back. `lg get --object-version <NUMBER>` downloads one.
- `lg gc <PATH> [--apply]` — Preview (default) or purge Trash and earlier versions past 30 days, then reclaim unreferenced chunks past the 30-day grace period.
- `lg compact <PATH> [--older-than-secs <SECS>]` — Copy live journal records forward and drop old segments.
- `lg rebuild-index <PATH>` — Rebuild `index.db` from LSN 0 by replaying the journal. Refuses if acknowledged history is damaged or missing; `--salvage-journal` accepts that loss and keeps the cut history as `*.orphan`.
- `lg backup start|status`, `lg verify-backup <BUNDLE_DIR>` and `lg restore <BUNDLE_DIR> <EMPTY_TARGET_DIR>` — Verified online backups and full-scrub restores onto a clean target.

### Accounts, Tokens and Data
- `lg user create|list|token|disable|enable|reset-password|delete` — Manage local accounts, quotas, and user-scoped tokens.
- `lg token mint|list|revoke <URL|PATH>` — Manage bearer tokens on a running node (`--token`/`LG_TOKEN`, or `--admin-username <USER> --admin-password-stdin`, which needs HTTPS, this machine, or `--insecure`) or in the directory of a stopped one. `--user <NAME>` limits a token to one account; `--replication`, `--replication-push` mint replication credentials.
- `lg put|get|list|delete|health|metrics|audit` — Fast streaming CLI client operations (reads `LG_TOKEN`). `lg put <URL> <NAME> -` stores what comes through a pipe.
- `lg mount <ENDPOINT> <MOUNT_PATH> [--token <TOKEN>] [--read-only]` — Private loopback WebDAV bridge with per-mount credentials (experimental).
- `lg p2p ticket <PATH>` / `lg p2p sync <PATH> <TICKET>` / `lg discover` — TLS-pinned WAN P2P sync and LAN UDP discovery (experimental).
- `lg service generate <PATH> [--user <NAME>] [--key-file <FILE>] [--target systemd|launchd|windows]` — Print what starts the daemon with the system, and how to install it.
- `lg tls fingerprint <PATH>`

---

## SDK Quick Examples

### Rust (`lg-sdk`)
```rust
use lg_sdk::Client;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::danger_insecure_tls("https://127.0.0.1:7700", Some("YOUR_TOKEN".into()))?;
    let meta = client.put("docs/hello.txt", &b"Hello, LocalGarage!"[..]).await?;
    let slice = client.get_range("docs/hello.txt", 0, Some(4)).await?;
    assert_eq!(slice, b"Hello");
    println!("Stored v{} at LSN {}", meta.version, meta.lsn);
    Ok(())
}
```

### Python (`sdk/python`)
```python
from localgarage import LocalGarageClient

with LocalGarageClient("http://127.0.0.1:7700", token="YOUR_TOKEN") as client:
    client.put_file("photos/trip.jpg", "./trip.jpg")
    for chunk in client.iter_bytes("photos/trip.jpg"):
        process(chunk)
```

### TypeScript (`sdk/typescript`)
```ts
import { LocalGarageClient } from "./sdk/typescript/src/index";

const client = new LocalGarageClient({ endpoint: "http://127.0.0.1:7700", token: "YOUR_TOKEN" });
await client.put("notes/todo.txt", new TextEncoder().encode("Ship it"));
const bytes = await client.get("notes/todo.txt");
```

---

## REST API

**[docs/API.md](docs/API.md)** is the contract: every request, field and error that stays the same within 1.x. In short:

```bash
curl -H "Authorization: Bearer $LG_TOKEN" -T trip.jpg http://127.0.0.1:7700/v1/objects/photos/trip.jpg
curl -H "Authorization: Bearer $LG_TOKEN" http://127.0.0.1:7700/v1/objects?prefix=photos/
```

Every error is `{"error": "a sentence", "kind": "a_word"}`. A write is answered with success only after it is on the disk.

---

## Testing & Verification

```bash
# Format & strict Clippy
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings

# Full workspace tests (including restore drill)
cargo test --workspace

# Crash suite (kills real processes mid-write, and cuts the power at every flush)
cargo test -p lg-testkit --profile crash

# Extended deterministic restart soak (nightly/release)
cargo test -p lg-testkit --profile crash --test crash -- --ignored --nocapture

# Update a vault from an older version and take it back
bash scripts/compat.sh <older lg> target/release/lg

# Frontend & SDK suites
(cd web && bun run typecheck && bun run build && bun run desktop:build && bun run bundle:check)
(cd sdk/typescript && bun run build && bun test)
python3 -m unittest discover -s sdk/python/tests -v
```

---

## License

Dual-licensed under [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT) at your option.
