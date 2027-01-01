# `@localgarage/client`

Typed browser, Bun, and Node client for the LocalGarage [API](../../docs/API.md).

```ts
import { LocalGarageClient } from "@localgarage/client";

const client = new LocalGarageClient({
  endpoint: "https://storage.example.test",
  token: process.env.LOCALGARAGE_TOKEN,
});

const page = await client.listObjects({ kind: "photo", limit: 100 });
const image = await client.get("photos/example.jpg");
```

The SDK includes authentication and browser sessions, owner-scoped library
filters and cursor pagination, HEAD/range/streaming response access,
thumbnails, bounded 4 MiB resumable uploads with progress/cancellation,
administrator account and audit APIs, diagnostics, verified-backup jobs,
maintenance operations, Drop tokens, and replication record helpers.

Errors are thrown as `LocalGarageError`. Branch on `error.kind` and
`error.status`; rate-limited errors expose `error.retryAfter`.

Every `put` carries an idempotency key (generated unless you pass one) and is
re-sent up to `WRITE_RETRIES` (3) times after `index_behind`, `index_stale`, `busy`, or
`upload_raced`, so a write the node committed is applied once. When retries
run out, `error.committed` says whether the write is nevertheless durable.

`uploadResumable` can go on after a lost connection or a reload of the page: keep the
id that `onSession` gives you, and pass it as `sessionId`. Only the chunks that are
missing are sent.

For browser sessions, use the default `credentials: "include"` behavior and
keep the daemon's CSRF token handling enabled. Bearer tokens remain the
recommended option for scripts and service clients. The SDK uses the platform
TLS trust store and rejects `lg://` URIs carrying `fp=` because the Fetch API
cannot enforce that pin. Use a trusted HTTPS endpoint or the pinned Rust SDK
for fingerprint-based trust.

Build with:

```text
bun run build
```
