#!/usr/bin/env bash
# Checks that built programs start and store a file on this system:
#   scripts/smoke.sh <directory with lg and lg-tui>
set -euo pipefail

programs=$(cd "$1" && pwd)
lg="$programs/lg"
work=$(mktemp -d)
daemon=
finish() {
  if [ -n "$daemon" ]; then
    kill "$daemon" 2>/dev/null || true
    wait "$daemon" 2>/dev/null || true # Windows removes no open files
  fi
  cd /
  rm -rf "$work" || true
}
trap finish EXIT
cd "$work"

"$lg" --version
"$programs/lg-tui" --version
echo 'smoke-test-password' | "$lg" init vault --admin-username admin --admin-password-stdin
"$lg" serve vault --bind 127.0.0.1:7791 --allow-anonymous > daemon.log 2>&1 &
daemon=$!
url=http://127.0.0.1:7791
for _ in $(seq 50); do
  if "$lg" health "$url" > /dev/null 2>&1; then break; fi
  sleep 0.2
done
if ! "$lg" health "$url"; then
  cat daemon.log
  exit 1
fi

head -c 9000000 /dev/urandom > sent
"$lg" put "$url" smoke/file sent
"$lg" get "$url" smoke/file received
cmp sent received
echo "smoke test passed"
