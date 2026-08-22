# `@localgarage/client`

Typed browser, Bun, and Node client for the LocalGarage v0.7.2 API.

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

For browser sessions, use the default `credentials: "include"` behavior and
keep the daemon's CSRF token handling enabled. Bearer tokens remain the
recommended option for scripts and service clients. The SDK uses the platform
TLS trust store; P2P certificate fingerprint pinning remains in the Rust
replication client.

Build with:

```text
bun run build
```
