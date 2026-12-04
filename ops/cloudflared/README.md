# Cloudflare Tunnel production profile

LocalGarage can publish two separate loopback services through one Cloudflare
Tunnel:

```text
dashboard.example.com    -> http://127.0.0.1:3001  (PC React dashboard)
storage.example.com      -> http://127.0.0.1:7700  (daemon API / SDK)
```

This keeps the browser experience separate from the storage daemon while both
continue to use the same LocalGarage authentication, ownership, quota, upload,
and verified range-read contracts. The daemon must remain the only authority.

## Start the origins safely

Run the daemon with authentication enabled and a loopback bind. Do not use
`--allow-anonymous` for a tunnel or any non-loopback listener:

```powershell
cargo run --release -p lg-cli -- serve D:\LocalGarageData `
  --bind 127.0.0.1:7700
```

Build and serve the desktop bundle with Bun. `desktop:dev` is for local UI
development and must not be the tunnel origin:

```powershell
cd D:\personal-projects\LocalGarage\web
bun install
bun run desktop:typecheck
bun run desktop:build

$env:LG_DAEMON_URL = "http://127.0.0.1:7700"
$env:DESKTOP_PORT = "3001"
bun run desktop:serve
```

The Bun server now fails fast if the production bundle is missing, rejects
non-browser methods on static routes, strips hop-by-hop/public-host headers
before proxying, and adds browser security headers. It returns structured 502
responses when the daemon is unavailable.

## Configure the tunnel

Copy [`config.example.yml`](config.example.yml), replace the tunnel UUID,
credentials path, and hostnames, then run:

```powershell
cloudflared tunnel --config $env:USERPROFILE\.cloudflared\config.yml run REPLACE_WITH_TUNNEL_NAME
```

The config intentionally does not set `noTLSVerify`: the tunnel origins are
loopback HTTP services. If the origin moves to another machine, use HTTPS with
certificate verification or a private network path instead of disabling TLS
verification.

If only the dashboard is needed, remove the direct daemon hostname. Keeping the
API route is useful for `lg mount`, the Rust SDK, and other bearer-token
clients, but it increases the public attack surface.

## Cloudflare dashboard rules

Apply these rules after adding the published applications:

1. Enable Always Use HTTPS. Enable HSTS only after confirming every client,
   including the SDK and `lg mount` upstream connections, uses HTTPS. Keep
   the daemon's default `Secure` session cookies on the loopback origin.
2. Add a Cache Rule with `Bypass cache` for the entire daemon hostname.
3. Add a final `Bypass cache` rule for `/v1/*` on the dashboard hostname. Do
   not put a later `Cache Everything` rule after it.
4. Keep static dashboard assets cacheable if desired; the dashboard HTML is
   served with revalidation headers and hashed assets are immutable.
5. Enable the managed WAF rules and add rate limits for:

   ```text
   /v1/auth/login
   /v1/auth/password
   /v1/uploads/*
   ```

6. If Cloudflare Access is added, treat it as an outer perimeter only. Test
   browser sessions, bearer-token SDK calls, `lg mount` access to the API,
   resumable uploads, and HTTP range requests before depending on it.

LocalGarage still performs all account authentication and owner checks. Tunnel
or Access policy is not a replacement for the daemon's authorization.

## Upload and range-read checks

LocalGarage's browser uploader uses bounded 4 MiB resumable chunks, which avoids
Cloudflare's per-request body limit for large media. Full-object streaming PUTs
must still fit the active Cloudflare plan's request limit; large files should
use resumable sessions.

After starting both origins and the tunnel, verify:

```powershell
# Both ports should show Local/Loopback bindings, not 0.0.0.0 listeners.
Get-NetTCPConnection -State Listen -LocalPort 7700,3001 |
  Select-Object LocalAddress, LocalPort, State

# Dashboard security headers and HTML.
curl.exe -I https://dashboard.example.com/

# API must not be anonymously readable.
curl.exe -i https://storage.example.com/v1/objects

# With a valid user token and an existing object, this must return 206 and a
# correct Content-Range. Do not put the token in shell history in real use.
curl.exe -i -H "Authorization: Bearer REPLACE_WITH_TOKEN" `
  -H "Range: bytes=0-1023" `
  https://storage.example.com/v1/objects/path/to/file.mp4
```

Expected outcomes:

- Dashboard: `200`, `X-Content-Type-Options: nosniff`, and no indexing headers.
- Unauthenticated object list: `401`.
- Authorized range read: `206`, `Accept-Ranges: bytes`, and `Content-Range`.
- No direct Internet connection to ports `7700` or `3001`.
