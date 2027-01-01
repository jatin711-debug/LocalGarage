#!/usr/bin/env sh
# LocalGarage one-command bootstrap and launcher for Linux, macOS, and Termux.
# Secrets are generated/read in memory and passed to the Rust CLI through stdin.

set -eu

repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
data_dir=${LG_DATA_DIR:-data}
backup_root=${LG_BACKUP_ROOT:-}
bind_addr=${LG_BIND_ADDR:-127.0.0.1:7700}
web_port=${LG_WEB_PORT:-3001}
admin_username=${LG_ADMIN_USERNAME:-admin}
token_label=${LG_TOKEN_LABEL:-admin-local}
desktop_mode=${LG_DESKTOP:-auto}
tls=0
allow_insecure_cookies=${LG_ALLOW_INSECURE_COOKIES:-0}
mode=start
bin_path=${LG_BIN:-$repo_root/target/release/lg}
admin_password_file=${LG_ADMIN_PASSWORD_FILE:-}

usage() {
  cat <<'EOF'
Usage: scripts/bootstrap.sh [options]

  --data-dir PATH          Vault directory (default: data)
  --backup-root PATH       Verified backup bundle root (default: PATH/backups)
  --bind ADDRESS           Daemon bind address (default: 127.0.0.1:7700)
  --web-port PORT          PC dashboard port (default: 3001)
  --admin-username NAME    Initial administrator username (default: admin)
  --token-label LABEL      Label for the generated admin token
  --desktop auto|0|1       PC dashboard mode (default: auto)
  --tls                    Enable daemon TLS
  --allow-insecure-cookies Allow browser sign-in over HTTP on a trusted LAN
  --bin PATH               Release lg binary path
  --setup-only             Initialize/mint credentials, then exit
  --token-only             Mint a token for an existing admin account
  --start-only             Start an existing vault without setup
  --desktop-only           Build/start only the PC dashboard
  --no-desktop             Do not start the PC dashboard
  --start                  Initialize if needed and start the node
  --help                   Show this help

Set LG_ADMIN_PASSWORD_FILE to supply a password for a fresh vault. If it is
unset, a strong password is generated and printed once. Passwords and tokens
are never written to the vault or a credentials file.
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --data-dir) data_dir=$2; shift 2 ;;
    --backup-root) backup_root=$2; shift 2 ;;
    --bind) bind_addr=$2; shift 2 ;;
    --web-port) web_port=$2; shift 2 ;;
    --admin-username) admin_username=$2; shift 2 ;;
    --token-label) token_label=$2; shift 2 ;;
    --desktop) desktop_mode=$2; shift 2 ;;
    --tls) tls=1; shift ;;
    --allow-insecure-cookies) allow_insecure_cookies=1; shift ;;
    --bin) bin_path=$2; shift 2 ;;
    --setup-only) mode=setup; shift ;;
    --token-only) mode=token; shift ;;
    --start-only) mode=start-only; shift ;;
    --desktop-only) mode=desktop; shift ;;
    --no-desktop) desktop_mode=0; shift ;;
    --start) mode=start; shift ;;
    --help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [ "$mode" = start-only ]; then
  desktop_mode=0
fi

case "$bin_path" in
  /*) ;;
  *) bin_path=$repo_root/$bin_path ;;
esac

if [ ! -x "$bin_path" ]; then
  echo "Release binary not found at $bin_path; building it..."
  cargo build --workspace --release
fi
if [ ! -x "$bin_path" ]; then
  echo "Could not find executable: $bin_path" >&2
  exit 1
fi

data_parent=$(dirname -- "$data_dir")
data_leaf=$(basename -- "$data_dir")
mkdir -p "$data_parent"
data_dir_abs=$(CDPATH= cd -- "$data_parent" && pwd)/$data_leaf
if [ -z "$backup_root" ]; then
  backup_root=$data_dir_abs/backups
fi
has_vault=0
if [ -d "$data_dir_abs/journal" ]; then has_vault=1; fi

random_password() {
  if command -v openssl >/dev/null 2>&1; then
    openssl rand -hex 24
  else
    od -An -N24 -tx1 /dev/urandom | tr -d ' \n'
  fi
}

read_admin_password() {
  if [ -n "$admin_password_file" ]; then
    if [ ! -f "$admin_password_file" ]; then
      echo "LG_ADMIN_PASSWORD_FILE does not exist: $admin_password_file" >&2
      exit 1
    fi
    password=$(sed -n '1p' "$admin_password_file")
  else
    password=$(random_password)
  fi
  if [ "${#password}" -lt 12 ]; then
    echo "Administrator password must be at least 12 characters." >&2
    exit 1
  fi
  printf '%s' "$password"
}

mint_admin_token() {
  token_output=$($bin_path user token "$data_dir_abs" "$admin_username" "$token_label")
  token=$(printf '%s\n' "$token_output" | sed -n 's/^Token:[[:space:]]*//p' | tail -n 1)
  if [ -z "$token" ]; then
    echo "Could not parse the generated admin token." >&2
    printf '%s\n' "$token_output" >&2
    exit 1
  fi
  printf '%s\n' "$token"
}

if [ "$mode" = setup ] || [ "$mode" = start ]; then
  if [ "$has_vault" -eq 0 ]; then
    password=$(read_admin_password)
    echo "Initializing LocalGarage vault at $data_dir_abs..."
    printf '%s\n' "$password" | "$bin_path" init "$data_dir_abs" \
      --admin-username "$admin_username" --admin-password-stdin
    has_vault=1
    echo "Administrator password (save it now): $password"
    echo "Minting a user-scoped administrator token..."
    echo "Administrator API token (save it now): $(mint_admin_token)"
  else
    echo "Vault already initialized at $data_dir_abs; administrator password unchanged."
    echo "For another administrator API token: make token"
  fi

  echo "Embedded dashboard: http://127.0.0.1:${bind_addr##*:}/app"
fi

if [ "$mode" = token ]; then
  if [ "$has_vault" -eq 0 ]; then
    echo "Vault is not initialized: $data_dir_abs" >&2
    exit 1
  fi
  echo "Administrator API token: $(mint_admin_token)"
  exit 0
fi

if [ "$mode" = setup ]; then
  echo "Setup complete. Start with: make serve DATA_DIR=$data_dir_abs"
  exit 0
fi

if [ "$mode" = desktop ]; then
  desktop_mode=1
fi

desktop_pid=
is_android=0
if uname -a 2>/dev/null | grep -qi android; then is_android=1; fi
if [ "$desktop_mode" = 1 ] || { [ "$desktop_mode" = auto ] && [ "$is_android" -eq 0 ]; }; then
  if command -v bun >/dev/null 2>&1; then
    web_dir=$repo_root/web
    if [ ! -d "$web_dir/node_modules" ]; then
      (cd "$web_dir" && bun install --frozen-lockfile)
    fi
    (cd "$web_dir" && bun run typecheck && bun run desktop:build)
    mkdir -p "$data_dir_abs/logs"
    LG_DAEMON_URL="http://127.0.0.1:${bind_addr##*:}" \
      DESKTOP_PORT="$web_port" bun --cwd "$web_dir" run desktop:serve \
      >"$data_dir_abs/logs/desktop.log" 2>&1 &
    desktop_pid=$!
    echo "PC dashboard: http://127.0.0.1:$web_port"
    echo "Desktop runtime: Bun (PID $desktop_pid)"
  elif command -v deno >/dev/null 2>&1; then
    web_dir=$repo_root/web
    if [ ! -d "$web_dir/node_modules" ]; then
      (cd "$web_dir" && deno install)
    fi
    if [ "$is_android" -eq 1 ]; then
      echo "Android/Termux: TypeScript 7 native typecheck is unavailable; running the Vite production build."
      (cd "$web_dir" && deno task desktop:build)
    else
      (cd "$web_dir" && deno task typecheck && deno task desktop:build)
    fi
    mkdir -p "$data_dir_abs/logs"
    daemon_port=${bind_addr##*:}
    (
      cd "$web_dir"
      LG_DAEMON_URL="http://127.0.0.1:$daemon_port" \
        DESKTOP_PORT="$web_port" \
        exec deno run \
          --allow-env \
          "--allow-net=127.0.0.1:$web_port,127.0.0.1:$daemon_port" \
          "--allow-read=$web_dir/desktop-dist" \
          desktop-server.deno.ts
    ) >"$data_dir_abs/logs/desktop.log" 2>&1 &
    desktop_pid=$!
    echo "PC dashboard: http://127.0.0.1:$web_port"
    echo "Desktop runtime: Deno (PID $desktop_pid)"
  elif [ "$desktop_mode" = 1 ]; then
    echo "LG_DESKTOP=1 was requested but neither Bun nor Deno is installed." >&2
    exit 1
  else
    echo "Bun/Deno not found; using the embedded /app dashboard."
  fi
fi

cleanup() {
  if [ -n "$desktop_pid" ] && kill -0 "$desktop_pid" 2>/dev/null; then
    kill "$desktop_pid" 2>/dev/null || true
    wait "$desktop_pid" 2>/dev/null || true
  fi
}
trap cleanup EXIT INT TERM

if [ "$mode" = desktop ]; then
  wait "$desktop_pid"
  exit 0
fi

set -- serve "$data_dir_abs" --bind "$bind_addr" --backup-root "$backup_root"
if [ "$tls" -eq 1 ]; then set -- "$@" --tls; fi
if [ "$allow_insecure_cookies" = 1 ]; then set -- "$@" --allow-insecure-cookies; fi
if [ -n "${LG_KEY_FILE:-}" ]; then set -- "$@" --key-file "$LG_KEY_FILE"; fi
if [ -n "${LG_PASSPHRASE_FILE:-}" ]; then
  if [ ! -f "$LG_PASSPHRASE_FILE" ]; then
    echo "LG_PASSPHRASE_FILE does not exist: $LG_PASSPHRASE_FILE" >&2
    exit 1
  fi
  export LG_PASSPHRASE=$(sed -n '1p' "$LG_PASSPHRASE_FILE")
fi

echo "Starting authenticated LocalGarage daemon on $bind_addr..."
set +e
"$bin_path" "$@"
status=$?
set -e
exit "$status"
