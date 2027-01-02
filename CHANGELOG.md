# Changelog

What changes for people who run LocalGarage or use its API. Versions before
0.12.0 are described on the
[releases page](https://github.com/jatin711-debug/LocalGarage/releases).

How to update, and what to expect from it: [docs/UPGRADING.md](docs/UPGRADING.md).

## [0.12.0] - 2027-01-02

This release is about not losing files and staying up. It fixes several ways in
which acknowledged files could be lost or a node could be made unusable, so
updating is recommended for everybody.

### Before you update

- **Encrypted vaults:** start the new version with the passphrase you have
  always used. It is checked from now on. If files were stored with a mistyped
  passphrase, or with none, the daemon says so.
- **Python SDK:** update it together with the daemon. Older versions stop with
  an error when they ask for the status of an upload session.
- **`lgd` is gone.** Use `lg serve`; it takes the same data directory.
- **`--skip-lock` and `LG_SKIP_LOCK` are gone.** `lg token mint|list|revoke`
  now take the address of a running node. With a password instead of a token, it
  has to be `https://` or this machine, or `--insecure` has to allow it.
- **Overwritten files are kept for 30 days**, so the vault grows if you replace
  large files often. What older versions left behind from overwritten files is
  cleaned up 30 days after it was replaced.

### Your files

- A damaged byte in the newest part of the journal no longer costs every write
  after it. The daemon refuses to start and says what to do, instead of cutting
  the journal off.
- A wrong or missing vault passphrase is refused at the start. Before, new files
  were stored with the wrong key or in the clear.
- Backups compare every file with its hash. Before, a backup of a damaged vault
  reported success. `--allow-damaged` saves what can still be read.
- A crash followed by a power cut could lose files or keep the vault from
  opening. The tests now cut the power at every write.
- **New: older versions.** An overwritten file can be listed and brought back for
  30 days, in both dashboards and with `lg versions`. Old versions never cause an
  upload to be refused: they give way when an account reaches its limit.
- The background check of all files runs weekly at 10 MB/s, goes on after a
  restart, and no longer stops cleanup from running.
- The documentation no longer calls encrypted vaults "zero-knowledge". The contents
  of files are encrypted; names, sizes, dates and a hash of each file are not.
- A vault and its backups can only be opened by the user who made them. For
  existing ones on Linux and macOS, run `chmod 700` on the folder.

### Staying up

- Slow or stalled downloads no longer use up memory: 500 of them took 8 GB, and
  now all downloads together share 128 MB.
- One visitor of a Magic Drop link, or one slow client, can no longer keep
  everybody else from uploading.
- Stopping the daemon lets uploads finish, for up to 30 seconds.
- A node started with `--allow-anonymous` answers only to `localhost`, so that a
  web page you visit cannot reach it through your browser.
- A node that only this machine can reach no longer announces itself to the
  network.
- Somebody guessing passwords no longer keeps everybody from signing in.
- A specially made image can no longer use up the memory.
- An idle vault no longer rewrites its journal over and over.

### Uploads and downloads

- Uploads from the web dashboards work on a plain `http://` address in your
  network, and go on after a short interruption.
- `lg put <URL> <NAME> -` stores what comes through a pipe. Before, a pipe was
  stored as an empty file.
- Resuming a download after the file changed gets the whole new file. Before, it
  joined parts of both.
- Network folders (WebDAV): deleting a folder works, resumed downloads are
  complete, and moving a folder onto its parent is refused instead of trashing
  its neighbours.
- iPhone photos (HEIC) show a file icon instead of an error about damage.
- Thumbnails are deleted with the last copy of their photo.
- The Python and TypeScript SDKs can continue an interrupted upload, and refuse
  names such as `../trash`.

### API

- `PUT` and `DELETE` on objects honour `If-Match` and `If-None-Match`, and answer
  412 `precondition_failed`.
- `GET /v1/uploads/sessions/{id}` lists the `chunks` that have arrived.
- New: `/v1/versions`, `/v1/admin/tokens`, and `DELETE /v1/drop-tokens/{id}`.
- New answers: 503 `busy` when there are too many uploads at once; 415
  `thumbnail_unavailable` for images no thumbnail can be made of.
- The API is written down in [docs/API.md](docs/API.md), and
  [docs/COMPATIBILITY.md](docs/COMPATIBILITY.md) says what stays the same from now
  on and what is experimental.
- Every error under `/v1` is JSON with `error` and `kind`. Some were plain text, and
  a body that could not be understood was 422 instead of 400.
- 413 `quota_exceeded` if an account is full. Before, this was `object_too_large`,
  which now means that no account could store it.
- Errors about damage no longer show where files are on the server. The log does.
- If the disk is full to the last byte, the error says so (507 `out_of_space`), or
  that the daemon must be restarted (503 `journal_unusable`).
- Searching with `?tag=` on a node without an embedder is 503 `embedder_disabled`.
- Deleting an account forgets its password. To use it again, set a new one first.
- Refused: `PUT` with `Content-Range`, which replaced the whole object with one
  part of it; a token label that is in use.
- `GET /v1/system/diagnostics` no longer starts a full check unless asked with
  `fresh=true`.

### Downloads

- New: Linux on ARM64, such as a Raspberry Pi with a 64-bit system.
- The Linux programs run on Debian 12, Ubuntu 22.04 and newer.
- `lg-tui`, the terminal dashboard, is included, and so are the licenses.
- `SHA256SUMS` has the checksums, and
  `gh attestation verify <file> --repo jatin711-debug/LocalGarage` shows that a
  download was built from this repository.
- `lg service generate` writes a systemd unit that does not run as root, a
  working launchd file, and a scheduled task for Windows, where the service it
  described before could not start.
