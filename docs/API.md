# HTTP API (`/v1`)

This is the contract between the daemon and its clients. What is written here
stays as it is for all of 1.x; [COMPATIBILITY.md](COMPATIBILITY.md) says what
that means exactly. Anything a daemon does that is not written here can change.

## Basics

- Everything is below `http(s)://<node>/v1`. Bodies are JSON in UTF-8, except for
  the contents of objects.
- **Ignore fields you do not know.** New ones are added at any time.
- Times end in `_unix_ms` and are milliseconds since 1970 in UTC. Sizes are bytes.
- `null` and a field that is missing mean the same: there is no value.
- Whatever is called `id`, `hash`, `after` or `next_…` is a text to hand back
  as you got it. Its form can change.

### Signing in

| How | For |
|---|---|
| `Authorization: Bearer <token>` | Programs. A token made with `lg user token` or `lg token mint --user` acts for its account, with everything the account may do; one made without an account is an administrator of the whole node. |
| A session cookie | Browsers. `POST /v1/auth/login` with `{"username", "password"}` sets it and returns a `csrf_token`. Every request that changes something must carry it as `X-CSRF-Token`. Sessions end after 12 hours and when the daemon restarts. |

Members see only their own objects, and names are relative to their library. A
node token sees the objects of all accounts below `users/<account id>/`.

An account whose password was set by an administrator gets 403
`password_reset_required` for everything until it chooses its own with
`POST /v1/auth/password`.

### Errors

Every error has the same form:

```json
{ "error": "a sentence for people", "kind": "not_found" }
```

Branch on the status and `kind`, never on `error`. Kinds that matter to most
clients:

| Status | `kind` | Meaning |
|---|---|---|
| 400 | `bad_request`, `invalid_input` | The request makes no sense. |
| 401 | `unauthorized` | No credential, or one that is not valid (any more). |
| 403 | `csrf_required`, `scope_required`, `admin_required`, `account_required`, `password_reset_required` | Signed in, but not for this. |
| 404 | `not_found` | There is nothing by that name, or it belongs to somebody else. |
| 405, 415 | `method_not_allowed`, `unsupported_media_type` | Wrong method, or a JSON body without `Content-Type: application/json`. |
| 409 | `maintenance_deferred`, `backup_in_progress` | Something else is running. Try again later. |
| 412 | `precondition_failed` | The object is not the version named in `If-Match` or `If-None-Match`. |
| 413 | `too_large` | Larger than the node accepts for any object, or for one chunk. |
| 413 | `quota_exceeded` | It does not fit in what is left for this account. |
| 416 | `range_not_satisfiable` | The range starts after the end of the object. |
| 429 | `rate_limited` | Too many wrong passwords. Wait for `Retry-After` seconds. |
| 500 | `data_corrupt`, `data_missing` | The object is damaged on the disk. None of the damaged bytes are sent. |
| 503 | `index_behind` | **The write is stored.** See below. |
| 503 | `index_stale`, `upload_raced`, `busy` | Nothing was stored. Try again. |
| 503 | `vault_locked` | The vault is encrypted and the daemon was started without its key. |
| 503 | `journal_unusable` | The node could not write to its disk. It stores nothing more until it is restarted. |
| 507 | `out_of_space` | The disk is almost full: less than 1 GiB or 2 % of it is free. |

### Writing safely

A write is answered with success only after it is on the disk.

- Send `x-lg-idempotency-key: <anything unique>` with a `PUT`, and repeat the
  request with the same key if you get no answer. The object is stored once, and
  the repeated request gets the answer to the first.
- `index_behind` has `"committed": true`. The object is stored but cannot be seen
  yet; repeating the request with the same key gets the real answer.
- To change an object only if nobody else did, send the `ETag` you have as
  `If-Match`. `If-None-Match: *` stores an object only if there is none.

## Objects

| Request | |
|---|---|
| `PUT /v1/objects/{name}` | Store the body. 201 with an [object](#an-object). Replacing one keeps the version before for 30 days. |
| `GET /v1/objects/{name}` | Its contents. `?version=N` gets an older version. |
| `HEAD /v1/objects/{name}` | The same headers without the contents. |
| `DELETE /v1/objects/{name}` | Move it to Trash. 204. |
| `GET /v1/objects` | List objects. |
| `GET /v1/thumbnails/{name}` | A small picture of a photo, JPEG or WebP. 415 `thumbnail_unavailable` if the daemon cannot read that kind of image. |

Names are up to 1,024 bytes of UTF-8 with `/` between folders, percent-encoded in
the path. They cannot contain `..` as a part of their own. Some HTTP libraries
resolve `.` and `..` before they send a request, so refuse such names yourself.

Downloads have an `ETag`, `Accept-Ranges` and `Content-Length`, and honour `Range`
(one range), `If-None-Match` and `If-Range`. Every byte is checked before it is
sent. If damage is found in the middle of a download, the connection is closed
before the promised length is reached.

`PUT` with `Content-Range` is refused. Use an upload session to send an object in
parts.

### An object

```json
{
  "name": "docs/plan.txt", "object_id": "17d2…", "version": 2, "size": 6,
  "content_hash": "f4c1…", "mime_type": "text/plain; charset=utf-8",
  "lsn": 5, "deduplicated": false
}
```

`version` starts at 1 and grows by one with each replacement. `content_hash` is
the BLAKE3 hash of the contents, also in an encrypted vault.

### Listing

`GET /v1/objects` returns `{"objects": […], "next_after": "…" | null}`. Each
object has `name`, `size`, `version`, `content_hash`, `mime_type`,
`created_at_unix_ms`, `kind` (`photo`, `video`, `audio`, `document`, `code`,
`archive` or `other`, by the ending of the name) and, where there is one,
`captured_at`: when a photo was taken, by the camera's clock and without a time
zone.

| Parameter | |
|---|---|
| `limit` | At most this many, up to 10,000. The default is 1,000. |
| `after` | `next_after` of the page before, with the same other parameters. |
| `sort` | `name` (default) or `newest`: by the day a photo was taken, or else stored. |
| `prefix` | Names that start with this. |
| `q` | Names that contain this, in any letter case. |
| `kind`, `mime` | Only this kind or MIME type. |
| `from_unix_ms`, `to_unix_ms` | Stored in this time. |
| `min_size`, `max_size` | In bytes, inclusive. |

The answer also has `names`, which repeats the names of `objects` for old
clients, and `dates_pending` while photo dates are still being read.
`mode`, `tag`, `min_score` and `person` belong to the
[experimental](COMPATIBILITY.md#experimental) search by meaning and people.

## Upload sessions

For objects that are large, whose size is not known, or that should survive a
lost connection.

| Request | |
|---|---|
| `POST /v1/uploads/sessions` | `{"name"}` → 201 `{"session_id", "name"}`. |
| `PUT /v1/uploads/sessions/{id}/chunks/{seq}` | Send one part: `seq` counts from 0, and a part is up to 4 MiB. → `{"session_id", "seq", "hash", "len"}`. Sending it again replaces it. Parts can arrive in any order and at the same time. |
| `GET /v1/uploads/sessions/{id}` | What has arrived: `{"session_id", "name", "bytes", "chunk_count", "chunks": [{"seq", "hash", "len"}], "created_at_unix_ms", "updated_at_unix_ms"}`. Send what is missing to go on. |
| `POST /v1/uploads/sessions/{id}/commit` | Make the object of all parts, in order. → 201 with an [object](#an-object). |
| `DELETE /v1/uploads/sessions/{id}` | Give up. |

Nothing can be seen before the commit. A session nobody has touched for 24 hours
is removed. Sessions belong to one node and are not part of a backup.

## Trash and older versions

Deleted objects and replaced versions are kept for 30 days. Replaced versions of
an account with a storage limit go sooner, longest replaced first, when new files
need the room.

| Request | |
|---|---|
| `GET /v1/trash` | `{"objects": […], "next_after"}`, each with `deleted_at_unix_ms` and `expires_at_unix_ms` besides the fields of a listing. Takes `limit` and `after`. |
| `POST /v1/trash/restore` | `{"name"}` → 204. |
| `POST /v1/trash/restore-all` | 204, or 404 if Trash is empty. |
| `POST /v1/trash/purge` | `{"name"}`: delete it for good. 204. |
| `DELETE /v1/trash` | Empty Trash. 204, or 404 if it is empty. |
| `GET /v1/versions?name=` | `{"name", "versions": […], "next_before"}`, newest first. Each has `version`, `size`, `content_hash`, `created_at_unix_ms`, `current`, `superseded_at_unix_ms` and `expires_at_unix_ms`. Takes `limit` and `before`. |
| `POST /v1/versions/restore` | `{"name", "version"}` → 201 with an [object](#an-object): the old contents as a new version. |
| `POST /v1/versions/purge` | `{"name", "version"}`: delete one old version for good, or all of them without `version`. 204. |
| `DELETE /v1/versions` | Delete all old versions of all objects of the account. 204. |

## Account

| Request | |
|---|---|
| `POST /v1/auth/login` | See [Signing in](#signing-in). → `{"account_id", "username", "role", "csrf_token", "expires_at_unix_ms", "must_change_password", "quota_bytes", "usage_bytes", "old_version_bytes", …}`. |
| `POST /v1/auth/logout` | End the session. 204. |
| `GET /v1/auth/me` | Who the credential belongs to, with the fields above except `expires_at_unix_ms`, and `scopes`. |
| `POST /v1/auth/password` | `{"password"}`: replace a password that an administrator set. Ends all other sessions. |

`role` is `admin` or `member`. Administrators also get `node_capacity_bytes`,
`node_used_bytes`, `node_available_bytes` and `node_logical_usage_bytes`.

## Administration

For administrators only, except `health`.

| Request | |
|---|---|
| `GET /v1/health` | `{"status": "ok", "role", "node_id", "uptime_seconds", "next_lsn", "uploads_in_flight", "durability"}`. Needs no credential. |
| `GET /v1/metrics` | Counters in the Prometheus text format. Their names can change. |
| `GET /v1/system/diagnostics` | The state of the node. `status` is `healthy` if nothing is wrong. The other fields can change. `?fresh=true` reads all stored data first, which can take hours. |
| `GET /v1/admin/users` | A list of `{"id", "username", "role", "enabled", "deleted", "quota_bytes", "usage_bytes", "must_change_password"}`. |
| `POST /v1/admin/users` | `{"username", "role", "quota_bytes", "password"}`; all but the name can be left out. → 201 with the account and its `temporary_password`, which is shown once: the one given, or a random one. |
| `POST /v1/admin/users/{username}` | `{"enabled", "quota_bytes", "clear_quota"}`: change what is given. `"clear_quota": true` removes the limit. |
| `DELETE /v1/admin/users/{username}` | Turn the account off, and forget its password and tokens. Its files stay. To undo it, set a password and then enable it. |
| `POST /v1/admin/users/{username}/password` | `{"password"}`. Ends its sessions and tokens. The account must choose another at the next sign-in. |
| `POST /v1/admin/users/{username}/tokens/revoke` | End all its tokens and sessions. → `{"username", "revoked"}`. |
| `GET /v1/admin/tokens` | `{"tokens": [{"id", "kind", "label", "username", "scopes", "enabled"}]}`. |
| `POST /v1/admin/tokens` | `{"label", "username", "kind"}` → 201 with the token's fields and `token`, the secret, which is shown once. `kind` is `account` (default, needs `username`) or `node`. |
| `DELETE /v1/admin/tokens/{id}` | End a token at once. 204. |
| `GET /v1/admin/audit` | `{"events": […], "next_after"}`: who changed accounts, tokens and links. Takes `limit` and `after`. |
| `POST /v1/system/gc` | `{"apply": false}`: what would be removed for good because its 30 days are over. With `true`, remove it. |
| `POST /v1/system/scrub` | Read all stored data and compare it with its hashes. → `{"clean", …}`. |
| `POST /v1/system/pack` | Put small chunks together into larger files. |
| `POST /v1/system/compact` | Drop journal history that is no longer needed. |
| `POST /v1/system/backups` | `{"name", "allow_damaged"}` → 202 `{"job_id", "status"}`. |
| `GET /v1/system/backups/{job_id}` | `status` is `running`, `completed` or `failed`. |

The daemon removes expired files, packs, compacts and checks by itself. These
requests are for doing it now.

### Magic Drop links

A link lets somebody without an account send files to a node.

| Request | |
|---|---|
| `POST /v1/drop-tokens` | `{"label", "prefix", "expires_in_secs", "max_bytes"}` → 201 with the link's fields. **`id` is the secret part of the address** `/drop/{id}`. |
| `GET /v1/drop-tokens` | A list of links with `id`, `label`, `prefix`, `created_at_unix_ms`, `expires_at_unix_ms`, `max_bytes` and `bytes_uploaded`. |
| `DELETE /v1/drop-tokens/{id}` | End a link. 204. |
| `POST /drop/{id}/upload?name=` | Send a file through the link. 201. Needs no credential. |

## Not part of the contract

These exist and can change at any time, or go away
([experimental](COMPATIBILITY.md#experimental)):

- search by meaning: `/v1/search/status`, `/v1/search/reindex`;
- people in photos: `/v1/people`, `/v1/people/{id}`, `/v1/people/{id}/confirm`,
  `/v1/people/{id}/reject`, `/v1/faces/status`, `/v1/faces/rescan`,
  `/v1/faces/objects/{name}`;
- replication: `/v1/replication/records`, `/v1/replication/sync-commit`,
  `/v1/blobs/{hash}`, `/v1/system/promote`, and the token kinds `replication` and
  `replication_push`.

The dashboard at `/app` is a client like any other, and its files are not an API.
