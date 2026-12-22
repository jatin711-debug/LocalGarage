#!/usr/bin/env sh
# Installs everything the LocalGarage model server needs, then checks that it
# works. Nothing is installed system-wide: tools and packages stay in this
# folder, models in the Hugging Face cache. Safe to run again at any time.

set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
uv_version=0.13.5
device=auto
serve=0

usage() {
  cat <<'EOF'
Usage: sh ai/setup.sh [--cuda | --cpu] [--serve]

  --cuda    Install the NVIDIA GPU packages (default when a GPU is found)
  --cpu     Install the smaller CPU packages
  --serve   Start the model server when setup is done
  --help    Show this help
EOF
}

die() { echo "Error: $*" >&2; exit 1; }

for arg in "$@"; do
  case "$arg" in
    --cuda) device=cuda ;;
    --cpu) device=cpu ;;
    --serve) serve=1 ;;
    --help) usage; exit 0 ;;
    *) usage >&2; die "unknown option: $arg" ;;
  esac
done

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)
    target=x86_64-unknown-linux-gnu
    uv_sha256=f68d291c75783122dad58ab77def0e13f3233f358731db5d6d7e8715603b928f ;;
  Linux-aarch64)
    target=aarch64-unknown-linux-gnu
    uv_sha256=4bb69cf95ed13f23713bb7bc09f241896ea0c75b7c557e615a20604b82f9c403 ;;
  Darwin-arm64)
    target=aarch64-apple-darwin
    uv_sha256=743f85035a1996ecb350659e01cd9faea9709829be09b1b4b03c73eaf3c9cd73 ;;
  *) die "unsupported system: $(uname -s) $(uname -m)" ;;
esac

if [ "$device" = cuda ] && [ "$target" != x86_64-unknown-linux-gnu ]; then
  die "the GPU packages need Linux on x86_64; use --cpu here"
fi
if [ "$device" = auto ]; then
  device=cpu
  if [ "$target" = x86_64-unknown-linux-gnu ] && nvidia-smi >/dev/null 2>&1; then
    device=cuda
  fi
fi

echo "1/4 Getting uv $uv_version"
uv="$here/.tools/uv-$uv_version"
if [ ! -x "$uv" ]; then
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  url="https://github.com/astral-sh/uv/releases/download/$uv_version/uv-$target.tar.gz"
  fetch() {
    if command -v curl >/dev/null 2>&1; then
      curl --proto '=https' -fsSL "$url" -o "$tmp/uv.tar.gz"
    elif command -v wget >/dev/null 2>&1; then
      wget -q "$url" -O "$tmp/uv.tar.gz"
    else
      die "curl or wget is needed"
    fi
  }
  try=1
  until fetch; do
    [ "$try" -lt 5 ] || die "could not download uv"
    echo "  download failed, trying again" >&2
    sleep $((2 * try))
    try=$((try + 1))
  done
  if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "$tmp/uv.tar.gz" | cut -d ' ' -f 1)
  else
    actual=$(shasum -a 256 "$tmp/uv.tar.gz" | cut -d ' ' -f 1)
  fi
  [ "$actual" = "$uv_sha256" ] || die "uv download does not match its checksum"
  tar -xzf "$tmp/uv.tar.gz" -C "$tmp"
  mkdir -p "$here/.tools"
  cp "$tmp/uv-$target/uv" "$uv.tmp"
  chmod 755 "$uv.tmp"
  mv "$uv.tmp" "$uv"
fi

echo "2/4 Installing Python packages ($device; several GB the first time with a GPU)"
unset VIRTUAL_ENV UV_PROJECT_ENVIRONMENT || true
"$uv" sync --project "$here" --locked --extra "$device"
python="$here/.venv/bin/python"

echo "3/4 Downloading and verifying models (about 1.6 GB the first time)"
"$python" "$here/models.py"

echo "4/4 Testing the models"
"$python" "$here/server.py" --check
if [ "$device" = cuda ] &&
  ! "$python" -c 'import sys, torch; sys.exit(not torch.cuda.is_available())'; then
  echo "Warning: the GPU cannot be used, so models run on the CPU. Update the NVIDIA driver." >&2
fi

cat <<EOF

Setup is complete. Start the model server with:
  "$python" "$here/server.py"

Then connect LocalGarage by adding these to 'lg serve':
  --embedder-url http://127.0.0.1:8081/v1/embeddings --embedder-model google/embeddinggemma-2 \\
  --embedder-dim 256 --faces-url http://127.0.0.1:8081/v1/faces
EOF

if [ "$serve" = 1 ]; then
  echo
  exec "$python" "$here/server.py"
fi
