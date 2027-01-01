# What stays the same

LocalGarage is numbered like `1.4.2`. From 1.0 on:

- **1.4.2 → 1.4.3** fixes things. Nothing you rely on changes.
- **1.4 → 1.5** can add things.
- **1 → 2** can remove or change what is promised here.

Before 1.0, a new middle number (0.11 → 0.12) can change what is promised here.
[CHANGELOG.md](../CHANGELOG.md) then says so under "Before you update".

If security or the safety of files leaves no other choice, we break a promise
rather than keep a danger, and say so at the top of the changelog.

## Your vault

- **Every 1.x opens every vault that 0.11 or later wrote**, and every backup.
  Small vaults of released versions are part of the
  [tests](../crates/lg-core/tests/it/compat.rs).
- **You can go back to the version before.** Each release is tested by letting it
  and the latest one write to the same vault by turns
  ([`scripts/compat.sh`](../scripts/compat.sh)). If a release cannot be taken
  back, the changelog says so at the top.
- This is about `journal/`, `blobs/`, `node_id`, `SALT` and the folders that
  `lg backup` makes. `index.db`, `staging/` and `cache/` belong to the daemon: it
  builds them again when they are missing or from another version.

## The API

[API.md](API.md) is the contract. Within 1.x:

- No request, parameter, field, status or `kind` that is written there goes away
  or gets another meaning.
- New ones can come at any time. Clients must ignore fields they do not know, and
  treat a `kind` they do not know by its status.
- The Python, TypeScript and Rust clients follow the same numbers as the daemon.
  Any 1.x client works with any 1.x daemon; functions for something newer than the
  daemon return an error.

## The command line

Commands, options and environment variables of `lg` stay within 1.x, and so does
the meaning of the exit code: 0 is success, anything else is not.

What commands print is for people and can change. Programs should use the API, or
`--json` where a command has it.

## Experimental

These are useful, but we are still learning what they should be. They can change
in any release or be removed, and they have had less testing. None of them is
needed to run a node, and all are off unless you turn them on.

| | |
|---|---|
| Search by meaning and smart tags | `--embedder-*`, `/v1/search/*`, and the `mode`, `tag` and `min_score` parameters |
| People in photos | `--faces-*`, `/v1/people*`, `/v1/faces/*`, and the `person` parameter |
| The bundled model server | `ai/` |
| A second node | `--follow*`, `--sync-replication-to`, `--accept-sync-replication`, `lg promote`, `lg p2p`, `/v1/replication/*`, `/v1/blobs/*` |
| Mounting as a folder | `lg mount` and the WebDAV server behind it |
| Finding and reaching nodes | `lg discover`, `--auto-remote` |

Names you gave to people are stored like your files and stay readable. A second
node is not a backup: what is deleted on one is deleted on the other. Use
`lg backup` and keep the result on another disk.

## Where it runs

The [downloads](https://github.com/jatin711-debug/LocalGarage/releases) are tested
on Linux (x86-64 and ARM64, glibc 2.34 or newer, such as Debian 12,
Ubuntu 22.04 and RHEL 9), Windows and macOS on x86-64. The
macOS download for Apple Silicon is built but not tested by us. Android (Termux)
works when built from source, and is not tested automatically.
