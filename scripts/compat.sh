#!/usr/bin/env bash
# Checks that a vault can be updated, and taken back to the older version:
#   scripts/compat.sh <older lg> <newer lg>
# Both write to the same vault by turns, and nothing that either of them stored
# may be missing afterwards. See docs/COMPATIBILITY.md.
set -euo pipefail

older=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
newer=$(cd "$(dirname "$2")" && pwd)/$(basename "$2")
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
port=7792
url=http://127.0.0.1:$port
password='compat-test-password'

start() { # <program> [options...]
  local program=$1
  shift
  "$program" serve vault --bind 127.0.0.1:$port "$@" > daemon.log 2>&1 &
  daemon=$!
  for _ in $(seq 100); do
    if curl -sf --noproxy '*' "$url/v1/health" > /dev/null; then return; fi
    sleep 0.1
  done
  cat daemon.log
  exit 1
}

stop() {
  kill "$daemon"
  wait "$daemon" || true
  daemon=
}

api() { # <method> <path> [curl options...]
  local method=$1 path=$2
  shift 2
  curl -sS --fail-with-body --noproxy '*' -X "$method" -H "Authorization: Bearer $token" "$url$path" "$@"
}

store() { # <name> <bytes>: store random contents and remember them
  mkdir -p "sent/$(dirname "$1")"
  head -c "$2" /dev/urandom > "sent/$1"
  api PUT "/v1/objects/$1" --data-binary "@sent/$1" > /dev/null
}

remove() {
  api DELETE "/v1/objects/$1" > /dev/null
  rm "sent/$1"
}

turn() { # <name of this turn>: what somebody does between two updates
  store "$1/inline.txt" 100
  store "$1/one-chunk" 300000
  store "$1/many-chunks" 9000000
  store "$1/gone" 5000
  remove "$1/gone"
  store "overwritten" 20000
  api POST /v1/uploads/sessions -H 'Content-Type: application/json' -d "{\"name\":\"$1/session\"}" > session
  local id
  id=$(sed 's/.*"session_id":"\([^"]*\)".*/\1/' session)
  head -c 5000 /dev/urandom > "sent/$1/session"
  api PUT "/v1/uploads/sessions/$id/chunks/0" --data-binary "@sent/$1/session" > /dev/null
  api POST "/v1/uploads/sessions/$id/commit" > /dev/null
  api POST /v1/system/pack > /dev/null
}

check() {
  local name count=0
  while read -r name; do
    api GET "/v1/objects/$name" -o received
    cmp received "sent/$name"
    count=$((count + 1))
  done < <(cd sent && find . -type f | cut -c3-)
  local listed
  listed=$(api GET '/v1/objects?limit=1000' | grep -o '"content_hash"' | wc -l)
  if [ "$listed" -ne "$count" ]; then
    echo "there are $listed objects instead of $count"
    exit 1
  fi
  # Accounts are in the same history.
  local code
  code=$(curl -s --noproxy '*' -o /dev/null -w '%{http_code}' "$url/v1/auth/login" \
    -H 'Content-Type: application/json' -d "{\"username\":\"admin\",\"password\":\"$password\"}")
  if [ "$code" != 200 ]; then
    echo "the administrator cannot sign in: $code"
    exit 1
  fi
  echo "  $count objects are as they were stored"
}

trial() { # [options for serve...]
  rm -rf vault sent
  echo "$password" | "$older" init vault --admin-username admin --admin-password-stdin > /dev/null
  token=$("$older" user token vault admin compat | sed -n 's/^Token: *//p')
  echo "older version, new vault"
  start "$older" "$@"; turn first; check; stop
  echo "updated"
  start "$newer" "$@"; check; turn second; check; stop
  echo "taken back"
  start "$older" "$@"; check; turn third; check; stop
  echo "updated again"
  start "$newer" "$@"; check; stop
  for program in "$newer" "$older" "$newer"; do
    echo "index rebuilt by $("$program" --version)"
    "$program" rebuild-index vault > /dev/null
    start "$program" "$@"; check; stop
  done
}

echo "== $("$older" --version) and $("$newer" --version)"
trial
echo "== an encrypted vault"
trial --passphrase 'compat test passphrase'
echo "compatibility test passed"
