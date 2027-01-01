# Security policy

## Reporting a vulnerability

Please report security problems privately, not in a public issue. On the
repository's **Security** tab choose **Report a vulnerability**.

Include the version (`lg --version`), your operating system, how the node is
exposed (loopback, LAN, tunnel), and the steps to reproduce the problem. Use
test data, and leave out real passwords, tokens and personal files.

LocalGarage is maintained in spare time. There is no guaranteed response time
and no bug bounty. Reports are handled as quickly as possible, and reporters are
credited in the release notes unless they prefer otherwise.

## Supported versions

Only the latest release receives security fixes.

## Running a node safely

- Keep the daemon on `127.0.0.1`, or use `--tls`. To reach it from outside, put
  a tunnel or a TLS proxy in front of it; see
  [ops/cloudflared/README.md](ops/cloudflared/README.md).
- Never publish a node started with `--allow-anonymous`. It answers only to
  requests for `localhost`, so that web pages and tunnels do not get through.
- A token of an administrator account has full administrator rights. Use a
  member account for everyday clients.
- Anyone who can read the data directory can read your files, unless the vault
  is encrypted. Give access to it only to the account that runs the daemon.
- Vault encryption covers the contents of files. Names, sizes, dates and a hash of
  each file can be read by anyone who can read the data directory, which is enough
  to tell whether it holds a file they already have.

Known limitations and their severity are listed in
[docs/THREAT_MODEL.md](docs/THREAT_MODEL.md).
