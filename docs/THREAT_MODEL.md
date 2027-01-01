# Threat model review: sessions, CSRF, tokens, proxying, tickets, redaction

Reviewed against `development` at `f3d07fc` on 2026-12-03. Every statement
about behaviour below comes from reading the code at the cited `path:line`;
nothing was built or run for this review, so the findings are reasoned from
code, not reproduced. Where the documentation says something different, the
discrepancy is listed in the findings table.

**Status.** F1, F2, F6 and F8 were fixed together with this review, each with
a regression test in `crates/lg-daemon/tests/it/authz.rs`; the sections below
describe the code as reviewed, before those fixes. A later pass fixed F3
and F4 (524603d) and F5 (bb46bb8), and another fixed F16, F20 and the key file
part of F17. 0.12 fixed F15, F17, F19, F22, F23, F27 to F29 and F31 to F33, and
parts of F7, F9, F12 and F18, as recorded in the findings table. Remaining work is tracked in [`PRODUCTION_HARDENING_PLAN.md`](PRODUCTION_HARDENING_PLAN.md).

Severity scale: **high** is directly exploitable for unauthorized data access
or loss; **medium** is exploitable under realistic conditions or defeats a
stated protection; **low** needs unusual conditions or a privileged first
step; **info** is hardening or latent risk.

## System boundaries

- The daemon (`crates/lg-daemon`) is the only authority. It accepts three
  kinds of caller: browser sessions (cookie), bearer credentials
  (`Authorization: Bearer`), and Drop capability URLs (`/drop/{id}`).
- The embedded UI (`/app`), the dashboard (`/`), and Drop pages are served
  from the daemon's own origin. The optional desktop server
  (`web/desktop-server.ts`, `web/desktop-server.deno.ts`) is a second origin
  that proxies `/v1/*` to the daemon.
- Public exposure is through Cloudflare Tunnel to loopback origins
  (`ops/cloudflared/config.example.yml`). The daemon sees every tunnelled
  request as coming from 127.0.0.1.
- Replication peers authenticate with bearer credentials; P2P tickets carry
  one plus a certificate pin.
- `lg mount` runs a local WebDAV bridge (`crates/lg-sdk/src/webdav.rs`) that
  holds a bearer token on the client machine.

---

## 1. Browser sessions

**Assets.** Session secrets, the per-session CSRF token, account passwords
and their Argon2 verifiers, the one-time onboarding password.
**Trust boundary.** Browser to daemon, possibly through Cloudflare and the
desktop proxy.

**What the code does.**

- Login (`crates/lg-daemon/src/routes.rs:153-235`) normalizes the username
  (`:157`), checks the per-username limiter (`:159`), copies the verifier out
  of the token store (`:170`), and runs Argon2 on the blocking pool behind a
  two-slot semaphore with a 10 s queue timeout (`:143-148`, `:171-179`).
  Unknown and disabled accounts are checked against a dummy hash so timing
  does not reveal which usernames exist (`crates/lg-daemon/src/auth.rs:456-473`,
  `:1414-1426`). After Argon2 the account is re-read; a disable or reset that
  landed meanwhile refuses the login (`routes.rs:189`, `auth.rs:478-487`).
- Argon2 is `argon2::Argon2::default()` from argon2 0.5 (`auth.rs:1380`,
  `:1440`): Argon2id with the crate's default cost, which the code itself
  describes as about 19 MiB per check (`routes.rs:143`). The stored format
  `argon2id$v1$<salt>$<digest>` (`auth.rs:1383-1387`) does not record the cost
  parameters, so verifiers depend on the crate default never changing.
- Session secret and CSRF token are each 32 random bytes, hex-encoded
  (`auth.rs:494-495`, `:1554-1564`). The store keeps only the BLAKE3 digest of
  the secret as the map key (`auth.rs:503-511`); the CSRF token is kept in
  memory in plaintext. Sessions are node-local and lost on restart.
- Cookie: `lg_session=<secret>; Path=/; Max-Age=43200; HttpOnly;
  SameSite=Lax`, plus `Secure` only when the daemon itself terminates TLS
  (`routes.rs:202-210`). No `__Host-` prefix, no `Domain`.
- Lifetime is an absolute 12 h (`auth.rs:37`, `:497`); there is no idle
  timeout and no renewal. Expired sessions are refused on lookup
  (`auth.rs:520`) and pruned only when a login finds 256 or more sessions
  (`auth.rs:500-502`).
- Each request re-reads the account, so a disabled account stops working at
  once and role or `must_change_password` changes apply to live sessions
  (`auth.rs:524-536`).
- Logout removes only the presented session (`routes.rs:237-245`,
  `lib.rs:358-362`). Admin disable, delete, password reset, and token
  revocation remove all of the account's sessions (`routes.rs:512`, `:555`,
  `:590`, `:630`). Replicated credential changes do the same on followers
  (`auth.rs:427-446`).
- The first-login change (`POST /v1/auth/password`, `routes.rs:681-734`)
  requires a session, a valid CSRF header, and refuses any `Authorization`
  header (`routes.rs:1751-1779`). It revokes the account's user tokens but
  **not its other sessions** (`routes.rs:710-714`).
- `must_change_password` is enforced in `authenticate` (`routes.rs:1729-1739`),
  which every library and admin route uses; only `GET /v1/auth/me`, logout,
  and the password change bypass it. Writes re-check it from the durable
  account under the engine (`routes.rs:1900`).
- There is no self-service password change for an account that is not in
  the temporary-password state (`routes.rs:1753-1755`).
- Account delete is a disable: it sets `enabled = false` and revokes tokens
  (`auth.rs:1121-1149`); `POST /v1/admin/users/{u}` with `enabled: true`
  re-enables a deleted account with its old password (`auth.rs:1184-1188`).
- An administrator's password reset of another account sets
  `must_change_password = false` (`auth.rs:1264-1267`), so the admin-chosen
  value is a permanent password.
- Login rate limiting (`crates/lg-daemon/src/rate_limit.rs`) is keyed by the
  normalized username, not by client: 10 failures in a 15-minute window give a
  5-minute cooldown (`:11-12`, `:72-75`). `allow_login` inserts an entry for
  any syntactically valid name before any password work (`:36-44`). The map
  is capped at 4096 keys and evicts an arbitrary key when over the cap
  (`:14`, `:130-138`).

**Threats considered and mitigations.**

| Threat | Mitigation in place |
|---|---|
| Session theft by script | `HttpOnly` cookie; CSRF token held only in JS memory (`web/src/main.tsx:49`, `web/desktop/main.tsx:24`). |
| Session forgery or guessing | 256-bit secret; lookup by digest. |
| Session fixation | New random secret on every login. |
| Use after disable or delete | Account re-read on every request; sessions dropped on disable. |
| Username enumeration by timing | Dummy Argon2 hash for unknown and disabled accounts. |
| Memory exhaustion via concurrent logins | Two Argon2 slots, 10 s queue timeout. |
| Online password guessing | Per-username limiter (weakened, see F4). |

**Residual risks.**

- F1: the first-login password change leaves other sessions valid. Sequence:
  attacker who intercepted the temporary password logs in (session A, held in
  the reset-only state); the user logs in (session B) and completes
  `POST /v1/auth/password`; session A now resolves to an account with
  `must_change_password = false` and has full library access until its 12 h
  expiry. Followers revoke in the same situation because the password hash
  changed (`auth.rs:433`), so primary and follower disagree.
- F3: `Secure` depends on daemon TLS. In the documented Cloudflare deployment
  the origins are plain HTTP, so the cookie is never `Secure`; the README
  defers HSTS (`ops/cloudflared/README.md:66-67`). An active network attacker
  can force a top-level `http://` navigation and read the cookie.
- F4 (since fixed): the limiter cap let an attacker evict a target's cooldown by
  sending thousands of logins for distinct non-existent usernames. Names without
  an account are now counted apart and cannot push out one that has.
- F7: anyone can keep an account whose name they know, including the only admin,
  in cooldown with 10 bad attempts per 15 minutes. Bearer tokens, open sessions
  and every other account are unaffected.
- Argon2 for account creation and password changes runs inside `blocking`
  while the engine lock is held (`routes.rs:445-457`, `:579-587`, `:700-708`),
  which stalls every write for the duration of one hash.

## 2. CSRF

**Assets.** Every state change an authenticated browser can make.
**Trust boundary.** Cross-origin and cross-site pages in the victim's browser.

**What the code does.** There is no CSRF middleware. Each mutating handler
calls `authenticate_mutating` (`routes.rs:1785-1813`) or
`require_admin_mutating` (`routes.rs:332-343`, which calls the former). With a
session cookie, the `X-CSRF-Token` header must equal the session's token
(`:1800-1811`); there is no `Origin` or `Referer` check. The token is returned
by login and by `GET /v1/auth/me` (`routes.rs:253-267`); there is no CORS
layer anywhere in the daemon, so a cross-origin page cannot read it.
Bearer callers skip the check (`:1792-1798`); that is safe for genuine bearer
tokens because browsers never attach them automatically. Anonymous mode skips
it (`:1789-1791`).

The skip condition is "any `Authorization` header is present", while
`AppState::principal` only treats a header beginning `Bearer ` as a bearer
credential and otherwise falls through to the cookie (`lib.rs:333-346`). A
request with the victim's cookie and `Authorization: Basic x` (or
`bearer x` in lower case) is therefore authenticated by the cookie and
exempted from the CSRF check (F6).

**Route enumeration** (router at `lib.rs:475-560`; handler lines in
`routes.rs`):

| Route | Handler | Credential | CSRF check |
|---|---|---|---|
| `POST /v1/auth/login` | `:153` | none | n/a; JSON body forces a CORS preflight cross-origin |
| `POST /v1/auth/logout` | `:237` | cookie, unverified | none |
| `POST /v1/auth/password` | `:681` | session only | yes (`:1771`) |
| `POST /v1/admin/users`, `POST`/`DELETE /v1/admin/users/{u}`, `POST .../password`, `POST .../tokens/revoke` | `:432`, `:476`, `:536`, `:569`, `:601` | admin | yes |
| `DELETE /v1/trash`, `POST /v1/trash/restore`, `/restore-all`, `/purge` | `:1033`, `:960`, `:983`, `:1011` | objects:write | yes |
| `PUT`/`DELETE /v1/objects/{*}` | `:1091`, `:1429` | objects:write | yes |
| `POST /v1/uploads/sessions`, `PUT .../chunks/{seq}`, `DELETE .../{id}`, `POST .../commit` | `:1484`, `:1512`, `:1638`, `:1600` | objects:write | yes |
| `POST /v1/system/compact`, `/promote`, `/pack`, `/scrub`, `/gc`, `/backups` | `:2737`, `:2793`, `:2832`, `:2882`, `:2948`, `:3014` | admin | yes |
| `POST /v1/drop-tokens` | `:3406` | admin | yes |
| `POST /v1/replication/sync-commit`, `PUT /v1/blobs/{h}` | `:2350`, `:2694` | push bearer only | n/a, cookie not accepted |
| `POST /drop/{id}/upload` | `:3156` | capability in path | n/a |

Every "yes" row is subject to the F6 bypass. GET routes with side effects:

| Route | Side effect | Credential |
|---|---|---|
| `GET /v1/system/diagnostics[?fresh=true]` (`:2992`) | full payload scrub and SQLite `integrity_check` (`crates/lg-daemon/src/diagnostics.rs:79-113`); cache TTL 5 s (`crates/lg-daemon/src/cache.rs:17`), bypassed by `fresh=true` | admin, cookie accepted |
| `GET /v1/thumbnails/{*}` (`:1293`) | writes a derived cache file (`:1358-1376`) | objects:read, cookie accepted |
| `GET /v1/replication/records` (`:2244`) | records a follower ack that holds back compaction (`:2261`) | pull bearer |

**Threats and mitigations.** Cross-site form POSTs carry no cookie
(`SameSite=Lax`). Same-site sibling hosts (the README's
`dashboard.example.com` and `storage.example.com` are same-site) do carry it,
and for those the CSRF token is the defence. JSON-bodied routes cannot be sent
by a form because axum's `Json` extractor requires `application/json`.
`X-Frame-Options: DENY` is set on every response (`lib.rs:583`).

**Residual risks.**

- F2: `GET /v1/system/diagnostics?fresh=true` performs the same full scrub
  that `POST /v1/system/scrub` now guards (`routes.rs:2883-2885`), but as a
  cookie-authenticated GET. `SameSite=Lax` sends the cookie on top-level
  navigations, so any site can trigger it with an auto-submitted
  `<form method="GET" action="https://<host>/v1/system/diagnostics">` with
  `fresh=true` while an admin is signed in. The work runs in `spawn_blocking`
  (`routes.rs:2998-3005`), which is not cancelled when the browser navigates
  away, so a meta-refresh loop stacks concurrent scrubs. It is not subject to
  the admin mutation rate limit.
- F6: the `Authorization`-presence test. Exploitable from a browser only
  where the browser attaches a non-Bearer `Authorization` header by itself
  (cached Basic/Digest/NTLM credentials for the host, e.g. behind a
  Basic-auth proxy) and the attacker is same-site. Low today, but it silently
  removes the only CSRF control if such a front end is ever added.
- F25: logout has neither authentication nor CSRF; a same-site page can sign
  the user out.
- CSRF tokens are compared with `!=` (`routes.rs:1771`, `:1805`), not in
  constant time. Not practically exploitable over a network.

## 3. Bearer tokens, Drop tokens, WebDAV bridge

**Assets.** Node tokens (`auth.token.<label>`), user tokens
(`auth.user-token.<id>`), replication pull and push tokens, Drop capability
ids, the token held by `lg mount`.
**Trust boundary.** Any network client; replication peers; local processes
on a machine running `lg mount`.

**What the code does.**

- All secrets are 32 random bytes from `getrandom` (`auth.rs:1554-1572`).
  Only BLAKE3 digests are stored for node, replication, and user tokens
  (`auth.rs:668-682`, `:953-962`), compared with a full-length
  constant-time compare (`auth.rs:1575-1584`).
- The daemon accepts bearer credentials only in the `Authorization` header
  with the exact prefix `Bearer ` (`lib.rs:333-339`, `:448-456`); there is no
  query-string token.
- Node tokens resolve to a `legacy-admin` principal with no account and scope
  `*` (`auth.rs:368-376`), so object names are not owner-prefixed: a node
  token reads and writes every account's library (`routes.rs:1815-1821`).
- User tokens carry scopes and an `enabled` flag but no expiry
  (`auth.rs:51-59`). `lg user token` always mints `objects:read` and
  `objects:write`, and so does `POST /v1/admin/tokens`. `Principal::can` returns true for any admin regardless
  of scope (`auth.rs:75-77`), and admin routes check only the role
  (`routes.rs:320-330`), so a user token on an admin account is a full admin
  credential that also bypasses CSRF.
- `scripts/bootstrap.sh` in its default `start` mode mints a new admin user
  token on every launch and prints it (`scripts/bootstrap.sh:16`, `:145-147`;
  same in `scripts/bootstrap.ps1:100-101`). Old ones remain valid.
- Revocation: `POST /v1/admin/users/{u}/tokens/revoke` disables all of an
  account's user tokens and sessions immediately (`routes.rs:601-637`).
  Any single token, of any kind, is revoked by
  `DELETE /v1/admin/tokens/{id}` (`lg token revoke <URL> <label>`); the daemon
  has stopped accepting it when the request returns. With the daemon stopped,
  `lg token revoke <PATH> <label>` does the same in the data directory.
- Replication pull tokens are accepted only by `GET /v1/replication/records`
  and `GET /v1/blobs/{h}` (`lib.rs:366-382`, `routes.rs:2249`, `:2649`); push
  tokens only by the two push routes and only on a node started with
  `--accept-sync-replication` (`routes.rs:1069-1078`, `:2355-2360`,
  `:2702-2706`). A push credential on a receiver can apply any record,
  including credential records (`routes.rs:2377-2380`), so it is
  administrator-equivalent on that receiver by design.
- `authorize_blob_read` (`lib.rs:409-415`) would let ordinary user tokens
  read raw blobs by hash, bypassing owner scoping; it is currently unused.
- Drop tokens: the id `drp_<16 hex chars>` (64 bits, `auth.rs:1529-1530`) is
  the credential and is stored in plaintext in journaled config
  (`auth.rs:1547-1549`), so it is in the index, in backups, and in the
  replication stream. Creating and revoking a link write a `SecurityEvent`
  that does not name the id. `DELETE /v1/drop-tokens/{id}`
  (`lg drop revoke <URL> <ID>`) stops a link, also for an upload under way.
  There is no upper bound on `expires_in_secs`. Uploads are
  confined to the prefix: `..` segments are rejected (`routes.rs:1994-2014`)
  and a non-account link may not write under `users/` (`routes.rs:3216-3223`).
  Expiry is checked before any storage work (`routes.rs:3175-3177`).
- Drop page: label and prefix are HTML-escaped (`crates/lg-daemon/src/drop_ui.rs:11-22`),
  but the page script inserts the uploader's local `file.name` into
  `innerHTML` (`drop_ui.rs:614-618`). No daemon-served HTML sets a
  Content-Security-Policy.
- Object downloads use a fixed content-type table with no `text/html` or SVG
  (`routes.rs:2056-2076`) and `nosniff` (`lib.rs:576`), so an uploaded HTML file
  is not rendered on the daemon origin.
- WebDAV bridge: `lg mount` binds it to `127.0.0.1:0` (`main.rs:1543-1545`).
  The bridge has no authentication of its own and does not check `Host`
  (`crates/lg-sdk/src/webdav.rs:62-110`); every request is forwarded with the
  mount's bearer token (`crates/lg-sdk/src/lib.rs:200-208`).

**Residual risks.**

- F5: any local process or user on the machine running `lg mount` can
  read, write, and delete the mounted account's objects through the bridge
  (`PROPFIND`, `GET`, `PUT`, `DELETE` to `http://127.0.0.1:<port>/`). A web
  page using DNS rebinding to 127.0.0.1 can do the same once it finds the
  port, because the bridge accepts any `Host`. Not tested.
- F8: self-XSS on the daemon origin through a crafted file name selected on
  a Drop page; because `/app` shares the origin, script can fetch
  `/v1/auth/me` for the CSRF token and act as any signed-in user.
- F9, F10, F11, F12 in the table.

## 4. Cloudflare and reverse proxying

**Assets.** Origin reachability, cache contents, client identity.
**Trust boundary.** Cloudflare edge to cloudflared to loopback origins.

**What the code does.**

- The daemon trusts no forwarding header. Nothing reads `X-Forwarded-For`,
  `CF-Connecting-IP`, `X-Forwarded-Proto`, or `Forwarded`; the HTTP server
  is started without connection info (`lib.rs:893`) and the TLS path discards
  the peer address (`lib.rs:859`). Rate limits are per username or per
  account (`rate_limit.rs:36`, `:84`), so they cannot be spoofed via headers
  but also cannot limit per client; `rate_limit.rs:1-5` defers that to the
  edge.
- The `Secure` cookie decision uses only `config.tls` (`routes.rs:202-206`).
- `/v1/*` responses get `Cache-Control: private, no-store` unless the
  handler set one (`lib.rs:571-590`); thumbnails opt into
  `private, max-age=3600` (`routes.rs:1388-1391`). `/drop/*` HTML has no
  cache header; the README asks for a cache bypass on the whole daemon host
  (`ops/cloudflared/README.md:68`).
- Default bind is `127.0.0.1:7700` (`lib.rs:112`, `main.rs:51`). Anonymous
  mode is refused on non-loopback binds (`lib.rs:600-606`); that check cannot
  see a tunnel or proxy in front of a loopback bind.
- `/v1/health` and `/v1/metrics` are unauthenticated (`routes.rs:747-786`).
  Since fixed for metrics, which now require an administrator (F16).
  Health returns a follower's `primary_url` (`routes.rs:770`); metrics return
  node capacity, logical and physical usage, and auth counters
  (`crates/lg-daemon/src/metrics.rs:10-44`).
- The UDP discovery responder binds `0.0.0.0:7701` whatever the HTTP bind
  and answers a 14-byte probe with the node id and endpoint
  (`crates/lg-daemon/src/discovery.rs:17-18`, `:33-58`).
- Desktop server: binds `127.0.0.1` (`web/desktop-server.ts:137`,
  `web/desktop-server.deno.ts:185`); forwards all request headers except a
  hop-by-hop list that includes `host` (`desktop-server.ts:33-43`, `:73-74`),
  so `Cookie`, `Authorization`, `X-CSRF-Token`, and Cloudflare headers reach
  the daemon; copies all upstream response headers including `Set-Cookie`
  (`:84-85`); sets a strict CSP on app HTML (`:58`) and `private, no-store` on
  API responses lacking a cache header (`:64`).

**Residual risks.**

- F3 (cookie never `Secure` behind the tunnel).
- F15: `--allow-anonymous` on a loopback daemon becomes an internet-facing,
  credential-free admin if tunnelled, and is reachable by DNS-rebinding pages
  on the same machine because `Host` is not validated. The README warns
  against it (`ops/cloudflared/README.md:17-18`); the code does not enforce it.
- F16 (since fixed): unauthenticated metrics expose node-wide capacity and
  usage, which DESIGN.md says members do not see.
- F22: discovery ignores the loopback-only intent; on a host with a public
  address it leaks node identity and is a small UDP reflector (~9x).
- The tunnel and desktop proxy add no authorization, as intended. Two
  same-site hostnames widen the set of origins that receive `SameSite=Lax`
  cookies; any XSS on one host can drive requests at the other.

## 5. P2P tickets

**Assets.** The bearer secret inside the ticket; the primary's entire history.
**Trust boundary.** Whoever receives the ticket string; the network path.

**What the code does.**

- A ticket is base64url JSON of `{node_id, endpoints, token, tls_fingerprint}`
  (`crates/lg-daemon/src/p2p.rs:20-47`): not signed, not encrypted, no expiry,
  no binding to a follower. `lg p2p ticket` requires HTTPS endpoints and
  embeds whatever `--token` the operator passes, unchecked
  (`main.rs:1132-1144`).
- `lg p2p sync` skips non-HTTPS endpoints and endpoints without a pin
  (`p2p.rs:83-89`) and builds a client whose verifier accepts only a leaf
  certificate whose SHA-256 matches the pin, while still verifying handshake
  signatures (`crates/lg-daemon/src/replication.rs:73-99`; same in the SDK,
  `lg-sdk/src/lib.rs:124-154`, `:1291-1330`). Hostname and CA are not checked,
  by design.
- With an intended pull token, the ticket grants every journal record and
  every chunk (`routes.rs:2244-2341`, `:2641-2692`). Records include account
  records with Argon2 verifiers, user-token digests, plaintext Drop ids, all
  object names, and audit events. Chunks are plaintext unless the vault is
  encrypted.
- The follower's requested `from_lsn` is recorded as its acknowledgement
  before it is validated (`routes.rs:2261`), and compaction keeps history from
  the slowest follower seen in the last 7 days
  (`replication.rs:172`, `:236-248`, `:270-275`).
- Revocation is `lg token revoke`, described in section 3.

**What leaks if a ticket is shared.** Read access to all tenants' objects
(and metadata even in an encrypted vault), offline cracking material for every
password, live Drop capabilities usable against the primary, and the ability
to stop journal compaction. It does not grant writes to the primary.

**Residual risks.** F11, F13, F14. The ticket is also accepted as a raw
base64 string (`p2p.rs:52-56`) and is typically pasted into chats; it should
be handled like a root credential.

## 6. Secret redaction

**Assets.** Passwords, bearer secrets, session cookies, the TLS private key,
the vault passphrase or key.

**What the code does.**

- Security events are built only from fixed strings and ids
  (`auth.rs:97-115`, all `detail` values are literals) and validated for
  length and NUL (`crates/lg-core/src/journal/record.rs:237-267`). The audit
  route returns exactly those fields (`routes.rs:645-675`). No secret was
  found in any event.
- Login successes and failures are counted in metrics but not journaled
  (`routes.rs:182-197`); Drop mint, promotion, and maintenance runs write no
  security event.
- No request-tracing layer is installed (`lib.rs:561-562`); `tower-http`'s
  `trace` feature is compiled in but unused. The `tracing` calls found log
  counts, hashes, URLs, and error strings; none logs a header, cookie,
  password, or token. Replication logs the primary's error body
  (`replication.rs:364`, `:368`), which contains only API error messages.
- `MasterKey` has a redacting `Debug` (`crates/lg-core/src/crypto.rs:42-46`).
  These derive `Debug` over plaintext secrets: `LoginRequest`,
  `CreateUserRequest`, `ResetPasswordRequest` (`routes.rs:121`, `:279`,
  `:303`), `FollowConfig` and therefore `DaemonConfig` (`replication.rs:23-29`,
  `lib.rs:70`), `P2pTicket` (`p2p.rs:20`), `ConnectionUri`
  (`lg-sdk/src/lib.rs:1277`). None is currently formatted with `{:?}`.
- API errors render `lg_core::Error` with `to_string()`
  (`crates/lg-daemon/src/api_error.rs:136-140`); `Io` and `BlobCorrupt`
  include absolute host paths (`crates/lg-core/src/error.rs:7`, `:54`).
  Scrub returns stray paths and backup status returns the bundle path to
  admins (`routes.rs:2925-2929`, `crates/lg-daemon/src/backup.rs:131`).
- Secrets on the command line: `--follow-token`, `--sync-token`,
  `--passphrase` (`main.rs:66-93`), `--token` on client commands, required on
  `audit` and `backup` (`main.rs:336-337`, `:400-412`), and `p2p ticket
  --token` (`main.rs:474-476`). Passwords are refused on argv and read from
  stdin (`main.rs:1007-1010`, `:1069-1072`); `LG_TOKEN` and `LG_PASSPHRASE`
  are environment fallbacks (`main.rs:557`, `:647`).
- Files holding secrets: `tls/key.pem` written with `fs::write` and default
  permissions (`crates/lg-daemon/src/tls.rs:83-84`); the journal and
  `index.db` hold Argon2 verifiers, token digests, and plaintext Drop ids;
  backups contain the journal segments and payloads (`crates/lg-core/src/backup.rs:71-80`, `:385-388`). No
  code sets file modes anywhere in the workspace.

**Residual risks.** F17, F18, F23, F24. The Drop id is the one secret stored
in recoverable form.

---

## Documentation and code disagreements

- `DESIGN.md:1037` says tickets "can be revoked at any time" with
  `lg token revoke <token_id>` and that ongoing sessions are rejected. The
  command takes a label, cannot run while the daemon holds the data
  directory, and takes effect only after restart.
- `DESIGN.md:1024` describes Drop ids as `drp_<16 hex bytes>`; the code uses
  16 hex characters, 8 bytes (`auth.rs:1530`).
- `DESIGN.md:931` says bearer tokens are hashed at rest; Drop capabilities are
  not.
- `DESIGN.md:372-373` says member responses do not expose node-wide capacity
  or usage; `/v1/metrics` exposes them without authentication (since fixed,
  F16).
- `ops/cloudflared/README.md:8` lists WebDAV on the daemon hostname and
  `:82` asks to test "WebDAV Basic authentication". The daemon serves no
  WebDAV and accepts no Basic authentication; the WebDAV bridge is local to
  the `lg mount` client and has no authentication at all.
- `DESIGN.md:321-326` describes revocation as immediate in memory; that holds
  for the HTTP admin routes only, not for CLI revocation.

## Findings

| ID | Area | Sev. | Description | Location | Suggested fix |
|---|---|---|---|---|---|
| F1 | Sessions | medium | **Fixed:** the change now signs out every other session of the account. First-login password change revokes user tokens but not the account's other sessions; a session opened with the leaked temporary password gains full access once the user changes it. Followers do revoke (inconsistent). | `crates/lg-daemon/src/routes.rs:710-714` | Call `revoke_account_sessions` and issue a fresh session for the caller, under the engine like `set_user_state`. |
| F2 | CSRF | medium | **Fixed:** `fresh` takes the CSRF check and mutation rate limit from a browser session, and only one full scan runs at a time (callers that waited share its result). `GET /v1/system/diagnostics?fresh=true` runs a full scrub, accepts the cookie, has no CSRF or rate limit; cross-site top-level navigation triggers it and scrubs stack. | `routes.rs:2992-3006`, `crates/lg-daemon/src/diagnostics.rs:79-113` | Serve only the cached snapshot on GET; move fresh collection to a CSRF-checked, rate-limited POST, or require bearer for `fresh`. Single-flight the scrub. |
| F3 | Sessions / proxy | medium | **Fixed.** Session creation and logout set `Secure` by default, including through a TLS-terminating proxy. | `routes.rs`, `session_cookie` | Plain HTTP browser access on a LAN requires an explicit opt-out. |
| F4 | Sessions | medium | **Fixed.** A login check allocates a username entry only after a failure. Active cooldowns survive capacity pressure. | `crates/lg-daemon/src/rate_limit.rs` | A shared budget of 128 failures per minute also limits attempts across names. The cost: a client that keeps failing 128 times a minute holds every password sign-in in cooldown for as long as it keeps going. Existing sessions and bearer tokens are unaffected; an edge rate limit (Cloudflare) is the mitigation. |
| F5 | Bearer / WebDAV | medium | **Fixed.** Each loopback bridge requires a generated mount password and validates the request authority before dispatch. | `crates/lg-sdk/src/webdav/auth.rs`, `crates/lg-cli/src/windows_mount.rs` | Manual clients use Basic or Digest. Windows receives credentials through the network provider API. |
| F6 | CSRF | low | **Fixed:** only a `Bearer` header exempts a request. CSRF is skipped when any `Authorization` header is present, but a non-`Bearer ` header falls through to cookie authentication. | `routes.rs:1792-1798`, `crates/lg-daemon/src/lib.rs:333-346` | Skip CSRF only when the principal was authenticated by a bearer token; reject non-Bearer `Authorization`. |
| F7 | Sessions | low | **Partly fixed:** failures against some names no longer hold up the others, and made-up names no longer count against accounts. Any client can hold any username, including the last admin, in a 5-minute cooldown indefinitely. | `rate_limit.rs:72-75` | Combine with edge per-IP limits; consider counting only failures against existing accounts. |
| F8 | CSRF / XSS | low | **Fixed** for file names (escaped); no CSP yet. Drop page writes `file.name` into `innerHTML` on the daemon origin; no CSP on daemon HTML. | `crates/lg-daemon/src/drop_ui.rs:614-618` | Use `textContent`; add a CSP to `/`, `/app`, and `/drop/*`. |
| F9 | Bearer | low | **Partly fixed:** the start scripts mint a token only when they create a vault. Tokens still do not expire; they can be listed and revoked on a running node. Before: No bearer token expires; bootstrap mints an additional admin-equivalent token on every start. | `crates/lg-daemon/src/auth.rs:51-59`, `scripts/bootstrap.sh:145-147` | Add `expires_at`; mint only during setup or replace the labelled token. |
| F10 | Bearer | low | **Accepted:** an account token does what its account may do, and [`API.md`](API.md) says so. No command or request makes one with other scopes. Before: Admin role overrides token scopes, so every user token on an admin account is full admin and CSRF-exempt. | `auth.rs:75-77`, `routes.rs:320-333` | Require an explicit `admin` scope for admin routes when the caller is a bearer token. |
| F11 | Bearer / P2P | low | **Fixed:** `DELETE /v1/admin/tokens/{id}`. Node, replication, and push tokens (and so tickets) can be revoked only with the daemon stopped. | `main.rs:991-997`, `crates/lg-core/src/engine.rs:3262-3290` | Add an admin HTTP revoke route that updates the in-memory store. |
| F12 | Drop | low | **Partly fixed:** links can be revoked (`DELETE /v1/drop-tokens/{id}`), creating and revoking one is audited, and an overflowing lifetime is refused. Drop ids are 64-bit plaintext capabilities in the journal, backups, and replication stream; no revoke, no lifetime bound, no audit event, unchecked `expires_in_secs * 1000`. | `auth.rs:1529-1549` | Store a digest keyed by a public id, add revoke and a maximum lifetime, use `checked_mul`, journal a `SecurityEvent`. |
| F13 | P2P | low | A pull-token holder can pin compaction at LSN 0 by polling `from_lsn=0`; the ack is recorded before validation. | `routes.rs:2261`, `crates/lg-daemon/src/replication.rs:236-248` | Record the ack only after a successful, in-range read; cap retention by size. |
| F14 | P2P | low | Tickets are unsigned, unexpiring, and carry any token the operator supplies, including a node admin token. | `crates/lg-daemon/src/p2p.rs:20-47`, `main.rs:1132-1144` | Mint a dedicated replication token inside `p2p ticket`; add an expiry. |
| F15 | Proxy | low | **Fixed:** a node without sign-in answers only when asked as `localhost` or a loopback address, and not to pages from elsewhere. Before: Anonymous mode's loopback check does not cover tunnels or DNS rebinding; the daemon does not validate `Host`. | `lib.rs:600-606` | Refuse anonymous mode when tokens exist or require an explicit unsafe flag; validate `Host` on loopback binds. |
| F16 | Proxy | low | **Fixed:** `/v1/metrics` requires an administrator. `/v1/metrics` is unauthenticated and exposes node capacity, usage, and auth counters (contradicts DESIGN.md:372). | `routes.rs:780-786` | Require admin or a metrics token, or bind metrics separately. |
| F17 | Redaction | low | **Fixed:** new vaults, backups and restored vaults can be entered by their owner only; `key.pem` is private also when an older version made it. Existing vaults keep their permissions (see [`UPGRADING.md`](UPGRADING.md)). Before: on Unix `key.pem` is readable by its owner only, also when an older version created it; the data directory still has default permissions. TLS private key and data directory created with default permissions. | `crates/lg-daemon/src/tls.rs:83-84` | Create `key.pem` with mode 0600 (and restrict the data dir) on Unix. |
| F18 | Redaction | low | Replication tokens, passphrase, and client tokens are accepted on argv. **Partly fixed:** `audit` and `backup` no longer require it; every client command reads `LG_TOKEN`. | `main.rs:66-93`, `:336-337`, `:400-412`, `:474-476` | Accept these from stdin, file, or environment only. |
| F19 | Sessions | low | **Fixed:** deleting an account forgets its password, and it cannot be enabled before an administrator sets another. Before: Account delete is a disable; re-enabling restores the old password. | `auth.rs:1121-1124`, `routes.rs:476-515` | Add a `deleted` flag that blocks re-enable, or clear the verifier on delete. |
| F20 | Sessions | low | **Fixed** for resets over HTTP of another account. `lg user reset-password` on the daemon host stays permanent on purpose, for recovery without a browser. Admin password reset sets `must_change_password = false`. | `auth.rs:1264-1267` | Set it to `true`, as account creation does. |
| F21 | Bearer / SDK | low | An `lg://` URI with `token=` but no `fp`/`tls` yields plain HTTP carrying the bearer. | `crates/lg-sdk/src/lib.rs:1388`, `:1402`, `:175-176` | Refuse a token on a non-TLS `lg://` URI unless the host is loopback. |
| F22 | Proxy | low | **Fixed:** a node on a loopback address does not answer discovery. Before: Discovery binds `0.0.0.0:7701` regardless of the loopback HTTP bind. | `crates/lg-daemon/src/discovery.rs:33-58` | Disable discovery when the HTTP bind is loopback, or bind it to the same interface. |
| F23 | Redaction | info | **Fixed** for damage and internal errors, whose details go to the log. Before: API errors include absolute host paths. | `crates/lg-daemon/src/api_error.rs:136-140` | Map path-bearing errors to fixed messages; log the detail. |
| F24 | Redaction | info | `Debug` derives on structs holding plaintext secrets. | `routes.rs:121`, `:279`, `:303`; `replication.rs:23`; `p2p.rs:20`; `lg-sdk/src/lib.rs:1277` | Hand-written redacting `Debug` impls. |
| F25 | CSRF | info | Logout has no authentication or CSRF check. | `routes.rs:237-245` | Require the CSRF header when a session is present. |
| F26 | Sessions | info | No `__Host-` prefix and first-match cookie parsing allow a same-site host to plant a session cookie. | `lib.rs:458-463` | Use `__Host-lg_session`. |
| F27 | Bearer | info | **Fixed:** removed. Before: Unused `authorize_blob_read` would let user tokens read any blob by hash. | `lib.rs:409-415` | Delete it. |
| F28 | Bearer | info | **Fixed:** non-ASCII input is refused. A malformed stored user-token hash aborts all later token checks (`?`), and `hex_bytes` can panic on non-ASCII input. Needs a journal write. | `auth.rs:350`, `:1453-1461` | `continue` on a bad record; validate ASCII hex. |
| F29 | Sessions | info | **Fixed:** 64 sessions per account, and the oldest one ends. Session map is unbounded per account; pruning removes only expired entries at 256+. | `auth.rs:500-502` | Cap sessions per account, evicting the oldest. |
| F30 | Sessions | info | Argon2 for account and password mutations runs with the engine lock held. | `routes.rs:445-457`, `:579-587`, `:700-708` | Hash before taking the engine lock. |
| F31 | Sessions | info | **Fixed:** the parameters behind `v1` are written out in the code and covered by a test. Argon2 cost parameters are not stored in the verifier. | `auth.rs:1383-1387` | Use the PHC string format with explicit parameters. |
| F32 | Proxy | info | **Fixed:** only administrators see it. Before: Health discloses a follower's `primary_url` without authentication. | `routes.rs:770` | Omit it from unauthenticated health. |
| F33 | Bearer | info | **Fixed:** the change is published while the engine is held. Before: `reset_user_password` and `revoke_user_tokens` update the in-memory store after releasing the engine, leaving a short window where old credentials still work. | `routes.rs:589-592`, `:627-631` | Publish under the engine as `set_user_state` does. |

## Not verified

- F4 and F5 are reasoned from code; neither the eviction rate nor the
  DNS-rebinding path was exercised.
- Browser behaviour (SameSite, top-level navigation, cached HTTP
  authentication) is assumed from current Chromium and Firefox defaults.
- The Argon2 cost figures come from the crate default and the comment at
  `routes.rs:143`; the crate source was not read.
- The TUI and the embedded dashboard script were checked only for raw HTML
  sinks; `web/src` and `web/desktop` contain none.
