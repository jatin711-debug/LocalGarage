# LocalGarage (`lg`)

[![Rust](https://img.shields.io/badge/rust-stable-brightgreen.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](LICENSE)
[![Tests](https://img.shields.io/badge/tests-127%20passed%20(100%25)-success.svg)]()

> **A durable, content-addressed storage engine in a single binary.**  
> Turn any ordinary machine — Windows PC, Linux box, macOS, NAS, or Raspberry Pi — into a verifiable network storage endpoint for your LAN.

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

---

## Quick Start Guide

### 1. Initialize Storage Directory
```bash
lg init ./my-storage
```

### 2. Mint an Authentication Token
```bash
lg token mint ./my-storage "my-laptop"
# Output: Token: 63a7f831331618a05c70704efd7a18cd...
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

---

## CLI Usage

### Object Storage Operations

```bash
# Upload a file
lg put https://127.0.0.1:7700 models/llama.bin ./llama.bin --token <TOKEN> --insecure

# Download an object
lg get https://127.0.0.1:7700 models/llama.bin ./downloaded.bin --token <TOKEN> --insecure

# List stored objects (supports prefix filtering)
lg list https://127.0.0.1:7700 --prefix models/ --token <TOKEN> --insecure

# Delete an object (tombstones version gracefully)
lg delete https://127.0.0.1:7700 models/llama.bin --token <TOKEN> --insecure

# Query node health and uptime
lg health https://127.0.0.1:7700 --insecure

# Query Prometheus metrics
lg metrics https://127.0.0.1:7700 --insecure
```

### Offline Node Maintenance

*(Run these when the daemon is stopped to perform direct maintenance on disk)*

```bash
# Check directory status, LSN, and database integrity
lg status ./my-storage

# Cryptographically verify every chunk on disk against its BLAKE3 hash
lg scrub ./my-storage

# Run garbage collection on tombstoned chunks past grace period
lg gc ./my-storage

# Run copy-forward compaction on old journal segments
lg compact ./my-storage --older-than-secs 86400

# Rebuild index.db from scratch by replaying journal history
lg rebuild-index ./my-storage
```

---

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
* `PUT /v1/objects/{*name}` — Upload binary payload. Returns `201 Created` with JSON metadata (`size`, `content_hash`, `version`, `lsn`, `deduplicated`). Supports optional `Idempotency-Key` header.
* `GET /v1/objects/{*name}` — Stream object payload. Supports `Range: bytes=start-end` returning `206 Partial Content`.
* `HEAD /v1/objects/{*name}` — Retrieve metadata headers (`Content-Length`, `ETag`, `X-Lg-Version`, `X-Lg-Object-Id`, `X-Lg-Lsn`) without reading body.
* `DELETE /v1/objects/{*name}` — Tombstone object. Returns `204 No Content`.
* `GET /v1/objects?prefix=&after=&limit=` — List live object names.

### Resumable Upload Sessions
* `POST /v1/uploads/sessions` — Open upload session: `{"name": "dataset.tar"}`.
* `PUT /v1/uploads/sessions/{id}/chunks/{seq}` — Stage an ordered chunk.
* `GET /v1/uploads/sessions/{id}` — Query staged chunks and byte count.
* `POST /v1/uploads/sessions/{id}/commit` — Commit session atomically into a durable object.
* `DELETE /v1/uploads/sessions/{id}` — Abort session and purge staged chunks.

### System & Diagnostics
* `GET /v1/health` — Node health status, uptime, next LSN, and in-flight upload counts.
* `GET /v1/metrics` — Prometheus-compatible metrics (`lg_requests_total`, `lg_bytes_in_total`, `lg_bytes_out_total`, `lg_puts_total`, `lg_gets_total`, `lg_deletes_total`, `lg_active_sessions`).

---

## Testing & Durability Guarantees

LocalGarage includes a dedicated crash-injection test harness (`lg-testkit`) verifying recovery across failpoints:

```bash
# Run all workspace tests (127 tests)
cargo test --workspace

# Run crash-injection failpoint suite
cargo test -p lg-testkit --release
```

### Verified Invariants:
1. **The commit point is the journal fsync**: Nothing acknowledges success until the commit record is durable on disk.
2. **Data before metadata**: Chunks are sealed and linked in `blobs/` before the journal commit referencing them is appended.
3. **No torn objects**: Sudden power loss or process kill during writes never produces corrupt or partial objects.
4. **Idempotent replay**: Scans and index updates reproduce the exact same state every single time.

---

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT) at your option.
