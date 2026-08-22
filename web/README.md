# LocalGarage web library

This directory contains two clients for the same v0.7 API. The embedded
Preact/TypeScript application is the low-memory universal fallback used by the
daemon and Termux. The desktop target is a richer React/TypeScript application
with local shadcn-style primitives, Vite builds, and a Bun production server.
Neither target uses CDN assets, remote fonts, or an external identity provider.

```powershell
bun install
bun run typecheck
bun run dev
```

For a complete local deployment, use the repository launcher instead of
starting the frontend separately: `./start-localgarage.sh` on Linux/macOS/
Termux, `start-localgarage.cmd` on Windows, or `make up`. The launcher uses
the React/Vite+Bun server when Bun is available on a PC and otherwise leaves
the daemon's embedded Preact app as the low-memory fallback.

The development server proxies `/v1/*` to `LG_DAEMON_URL` (default
`http://127.0.0.1:7700`) and serves the embedded-style `/app` routes locally.
For a production bundle, run `bun run build`; the generated `app.js` and
`app.css` are embedded into `lgd` at compile time.

The application uses authenticated account cookies, echoes the login CSRF token
on browser mutations, and uploads through the same bounded 4 MiB resumable
session protocol as other clients.

The dark dashboard includes Photos, Videos, and file-library views plus an
administrator account panel. Admins can create member accounts with an
optional logical plaintext quota; the response contains a generated one-time
password that must be handed to the user securely. The first login renders a
mandatory password-change screen, and the user cannot access library routes
until it succeeds. Quotas can be edited or cleared from the same panel.

Both dashboards expose a Trash screen. Object deletion is soft for 30 days:
the item leaves the live library immediately, can be restored after verifying
its chunks, and can be permanently purged individually or in bulk. Expired
trash is purged by the daemon before its normal safe GC pass; shared chunks
are reclaimed only when the content-addressed reference rules allow it.

The embedded UI uses small local Preact primitives in `src/components/ui.tsx`
with shadcn-inspired variants. Its output is embedded into the Rust daemon.

For the enhanced PC experience, run the separate React/Vite target:

```powershell
$env:LG_DAEMON_URL = "http://127.0.0.1:7700"
bun run desktop:dev
```

The Vite development server proxies `/v1/*` to the daemon. For a production
PC deployment, build and serve the static bundle with Bun:

```powershell
bun run desktop:typecheck
bun run desktop:build
bun run desktop:serve
```

This serves `http://127.0.0.1:3001` and keeps the embedded Preact app available
as the explicit lightweight fallback at the daemon's `/app` route. Both UIs
use the same authentication, filtering, resumable upload, quota, and
owner-isolation API contracts.

For an Internet-facing PC deployment, use the production server behind a
Cloudflare Tunnel and keep both the daemon and Bun server on loopback. The
desktop server rejects missing production bundles, applies browser security
headers, strips hop-by-hop proxy headers, and defaults proxied API responses to
private non-caching behavior. See
[`../ops/cloudflared/README.md`](../ops/cloudflared/README.md) for tunnel
configuration, cache rules, rate limits, and range/upload verification.
