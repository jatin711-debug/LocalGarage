# LocalGarage web library

This directory contains two clients for the same v0.7 API. The embedded
Preact/TypeScript application is the low-memory universal fallback used by the
daemon and Termux. The desktop target is a richer React/TypeScript application
with local shadcn-style primitives, Vite builds, and a Bun/Deno production
server. Bun is preferred on PC; Deno is supported for Termux hosts where Bun
is unavailable.
Neither target uses CDN assets, remote fonts, or an external identity provider.

```powershell
bun install
bun run typecheck
bun run dev
```

For a complete local deployment, use the repository launcher instead of
starting the frontend separately: `./start-localgarage.sh` on Linux/macOS/
Termux, `start-localgarage.cmd` on Windows, or `make up`. The launcher uses
the React/Vite server when Bun or Deno is available and otherwise leaves the
daemon's embedded Preact app as the low-memory fallback. Runtime selection is
Bun first, then Deno. `LG_DESKTOP=1` explicitly requests the richer React
server even on Android; `LG_DESKTOP=auto` keeps the embedded UI as the default
on Android.

The development server proxies `/v1/*` to `LG_DAEMON_URL` (default
`http://127.0.0.1:7700`) and serves the embedded-style `/app` routes locally.
For a production bundle, run `bun run build`; the generated `app.js` and
`app.css` are embedded into the daemon at compile time.

Commit the rebuilt files with the source change. CI rebuilds them and fails if
they differ, and the minified output changes between Bun versions, so build with
the version pinned as `packageManager` in `package.json`.

The application uses authenticated account cookies, echoes the login CSRF token
on browser mutations, and uploads through the same bounded 4 MiB resumable
session protocol as other clients.

The dashboard follows the system light or dark theme. It includes Photos,
Videos, and file-library views plus an administrator account panel. Admins can
create member accounts with an
optional logical plaintext quota; the response contains a generated one-time
password that must be handed to the user securely. The first login renders a
mandatory password-change screen, and the user cannot access library routes
until it succeeds. Quotas can be edited or cleared from the same panel.

Both clients cancel stale library and Trash requests, debounce server-side
searches, lazily decode thumbnails, and paginate at 120 objects. Timeline
sections use browser content containment, while grid video cards avoid eager
metadata reads; verified video bytes are requested only when the preview opens.
The React client additionally memoizes stable cards so upload progress updates
do not rerender the complete media grid. CI enforces raw bundle-size budgets
through `bun run bundle:check`.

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

On Termux without Bun, use Deno with the same prebuilt bundle:

```sh
deno install
# PC/Linux/macOS/Windows only: TypeScript 7 native typecheck
deno task typecheck
# Android/Termux: skip the command above and build directly
deno task desktop:build
LG_DAEMON_URL=http://127.0.0.1:7700 DESKTOP_PORT=3001 \
  deno run --allow-env \
  --allow-net=127.0.0.1:3001,127.0.0.1:7700 \
  --allow-read=./desktop-dist desktop-server.deno.ts
```

TypeScript 7.0.2 uses a native compiler and currently has no published
Android/ARM64 compiler package. Therefore the Android launcher skips only the
`tsc` typecheck and still runs the Vite production build; PC, Linux, macOS, and
Windows Deno launches continue to run the full typecheck. The `bun.lock`
compatibility warning printed by some Deno versions is non-fatal; Deno installs
the package graph from `package.json` and continues.

The repository launcher and Makefile perform this Bun-then-Deno selection
automatically. Use `make runtime-status` to see the available runtimes and
`make desktop-memory PID=<pid>` to monitor current RSS and peak memory for the
running Bun or Deno process. The Deno adapter serves static assets and proxies
`/v1/*`; it does not own authentication, storage, or upload logic.

The memory report measures the desktop server process only. On Android, the
browser tab hosting the React app and the Rust daemon have their own memory
usage, so measure those processes separately when checking the device budget.
RSS is the current resident memory and peak/HWM is the highest observed process
resident memory; neither is a fixed guarantee because workload, browser state,
and the runtime determine the final footprint.

This serves `http://127.0.0.1:3001` and keeps the embedded Preact app available
as the explicit lightweight fallback at the daemon's `/app` route. Both UIs
use the same authentication, filtering, resumable upload, quota, and
owner-isolation API contracts.

For an Internet-facing PC deployment, use the production server behind a
Cloudflare Tunnel and keep both the daemon and desktop server on loopback. The
desktop server rejects missing production bundles, applies browser security
headers, strips hop-by-hop proxy headers, and defaults proxied API responses to
private non-caching behavior. See
[`../ops/cloudflared/README.md`](../ops/cloudflared/README.md) for tunnel
configuration, cache rules, rate limits, and range/upload verification.
