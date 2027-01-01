# LocalGarage Python SDK

The Python client is a standard-library-only synchronous client for the
LocalGarage [API](../../docs/API.md). It works on desktop Python and Termux without adding a
runtime dependency.

```python
from localgarage import LocalGarageClient, LocalGarageError

client = LocalGarageClient("http://127.0.0.1:7700", token="...")
objects = client.list_objects(kind="photo", limit=100)
payload = client.get("photos/example.jpg")
```

The client includes:

- bearer-token and browser-session login/logout/password-reset flows;
- owner-scoped library filters, cursor pagination, HEAD, range reads, and
  thumbnail access;
- bounded resumable uploads (`SESSION_CHUNK_MAX` is 4 MiB), which can go on after a
  lost connection or a restart of your program: keep the id that `on_session` gives
  you, and pass it as `session_id`;
- administrator account, token-revocation, audit, diagnostics, backup, and
  maintenance helpers; and replication record/blob transfer helpers for
  replication-scoped credentials;
- structured `LocalGarageError` values with HTTP status, stable error kind, and
  `Retry-After` information;
- an idempotency key on every `put` (generated unless you pass one), re-sent up
  to `write_retries` (3) times after `index_behind`, `index_stale`,
  `upload_raced`, or `busy`, so a write the node committed is applied once. When retries
  run out, `error.committed` says whether the write is nevertheless durable.

`verify_tls=True` is the default. Use `ca_file` for a private CA. Disabling TLS
verification is only suitable for local development. The client rejects
`lg://` URIs carrying `fp=` because `urllib` cannot enforce that pin; use an
HTTPS endpoint with `ca_file`, the pinned Rust SDK, or the daemon's replication
worker instead.

The Python transport returns complete payloads as `bytes` by default. Use
`get_response(name, start=..., end=...)` when a caller needs a constant-memory
range stream and close the returned response. For constant-memory large
uploads, use `upload_file_resumable` or split a file into chunks and call
`create_upload_session` and `stage_chunk`; the daemon rejects chunks above the
fixed 4 MiB limit.
