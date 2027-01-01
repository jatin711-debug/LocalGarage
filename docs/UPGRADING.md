# Updating

## Every time

1. Read **Before you update** in the [changelog](../CHANGELOG.md), for every
   version between yours and the new one.
2. Make a backup, check it, and copy it to another disk:

   ```bash
   lg backup start http://127.0.0.1:7700 before-update
   lg verify-backup <vault>/backups/before-update
   ```

   The folder is another one if the daemon runs with `--backup-root`.

3. Check the download:

   ```bash
   sha256sum --check --ignore-missing SHA256SUMS
   gh attestation verify localgarage-*.tar.gz --repo jatin711-debug/LocalGarage
   ```

   The first says that the file is complete, the second that it was built from
   this repository. macOS has `shasum -a 256` instead of `sha256sum`.
4. Stop the daemon (Ctrl+C, or `sudo systemctl stop localgarage`). It finishes
   uploads for up to 30 seconds.
5. Replace `lg`, and `lg-tui` if you use it. Keep the old ones until you are
   satisfied.
6. Start it again, and look at `lg health http://127.0.0.1:7700` and your files.

The first start can take longer than usual if the index has to be changed or
built again: a few seconds for most vaults, and longer for hundreds of thousands
of files on a small computer. Your files are not rewritten.

Update the Python, TypeScript and Rust clients together with the daemon.

## Going back

Stop the daemon, put the old `lg` back, and start it. What the newer version
stored is still there. If a version cannot be taken back, the changelog says so at
the top; then restore the backup into an empty folder with `lg restore`.

## To 0.12 from 0.11 or earlier

- **Encrypted vaults.** The daemon now refuses to start with another passphrase
  than the vault's. If it refuses the one you have been using, files may have been
  stored with a mistyped passphrase earlier. Start v0.11.2 once more with each
  passphrase you may have used, and see which files it can open.
- **Permissions.** New vaults can only be opened by the user who made them. For one
  you have, on Linux and macOS: `chmod 700 <vault>`.
- **Service.** `lg service generate` now prints a definition that runs as a user of
  its own. If yours was made by an older version, it runs as root; the comments in
  the new one say how to change that.
- **`lgd`.** Start `lg serve <vault>` instead of `lgd serve <vault>`.
- **The dashboard over plain `http://` in your network** needs
  `--allow-insecure-cookies`, as before. The sign-in page now says so.
- Going back to v0.11.2 works. While it runs, it keeps replaced versions of files
  without removing them, and it does not know that an account was deleted rather
  than turned off.
