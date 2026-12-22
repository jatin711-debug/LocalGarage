# LocalGarage v0.7.2 deployment automation.
#
# Safe defaults:
#   - authentication is always enabled;
#   - the daemon binds to loopback;
#   - setup never writes passwords or tokens to disk;
#   - `clean` never deletes a vault.
#
# GNU Make works on Linux, macOS, and Termux. On Windows, use Git Bash, MSYS2,
# or the checked-in start-localgarage.cmd launcher. The React desktop runtime
# prefers Bun and falls back to Deno when Bun is unavailable.

.DEFAULT_GOAL := help
.SILENT:

DATA_DIR          ?= data
BACKUP_ROOT       ?= $(DATA_DIR)/backups
PORT              ?= 7700
BIND_ADDR         ?= 127.0.0.1:$(PORT)
WEB_PORT          ?= 3001
ENDPOINT          ?= http://127.0.0.1:$(PORT)
ADMIN_USERNAME    ?= admin
TOKEN_LABEL       ?= admin-local
DESKTOP           ?= $(if $(LG_DESKTOP),$(LG_DESKTOP),auto)
TLS               ?= 0
TUNNEL_NAME       ?= localgarage
TUNNEL_CONFIG     ?= ops/cloudflared/config.yml

# Keep bearer tokens in the child environment rather than interpolating them
# into a shell command line. Set/export LG_TOKEN before invoking `make drop`.
export LG_TOKEN

ifeq ($(OS),Windows_NT)
  PLATFORM        := Windows
  BIN_PATH         ?= target/release/lg.exe
  POWERSHELL       ?= powershell.exe
  BOOTSTRAP        := $(POWERSHELL) -NoProfile -ExecutionPolicy Bypass -File scripts/bootstrap.ps1
else
  UNAME_S         := $(shell uname -s 2>/dev/null)
  ifneq (,$(findstring Android,$(UNAME_S)))
    PLATFORM       := Android/Termux
  else
    PLATFORM       := $(UNAME_S)
  endif
  BIN_PATH         ?= target/release/lg
  BOOTSTRAP        := ./scripts/bootstrap.sh
endif

ifeq ($(PLATFORM),Windows)
  SERVICE_TARGET   := windows
else ifeq ($(PLATFORM),Darwin)
  SERVICE_TARGET   := launchd
else
  SERVICE_TARGET   := systemd
endif

ifeq ($(OS),Windows_NT)
  BOOTSTRAP_ARGS := -DataDir "$(DATA_DIR)" \
                    -BackupRoot "$(BACKUP_ROOT)" \
                    -Bind "$(BIND_ADDR)" \
                    -WebPort "$(WEB_PORT)" \
                    -AdminUsername "$(ADMIN_USERNAME)" \
                    -TokenLabel "$(TOKEN_LABEL)" \
                    -Desktop "$(DESKTOP)"
  ifeq ($(TLS),1)
    BOOTSTRAP_ARGS += -Tls
  endif
else
  BOOTSTRAP_ARGS := --data-dir "$(DATA_DIR)" \
                    --backup-root "$(BACKUP_ROOT)" \
                    --bind "$(BIND_ADDR)" \
                    --web-port "$(WEB_PORT)" \
                    --admin-username "$(ADMIN_USERNAME)" \
                    --token-label "$(TOKEN_LABEL)" \
                    --desktop "$(DESKTOP)"
  ifeq ($(TLS),1)
    BOOTSTRAP_ARGS += --tls
  endif
endif

ifeq ($(OS),Windows_NT)
  SETUP_MODE       := -SetupOnly
  TOKEN_MODE       := -TokenOnly
  START_MODE       := -StartOnly
  START_ALL_MODE   := -Start
  DESKTOP_MODE     := -DesktopOnly
  NO_DESKTOP_MODE  := -NoDesktop
  BIN_OPTION       := -Bin
else
  SETUP_MODE       := --setup-only
  TOKEN_MODE       := --token-only
  START_MODE       := --start-only
  START_ALL_MODE   := --start
  DESKTOP_MODE     := --desktop-only
  NO_DESKTOP_MODE  := --no-desktop
  BIN_OPTION       := --bin
endif

.PHONY: all help build web-typecheck web-build runtime-status desktop-memory init setup token serve up run start desktop tunnel drop status doctor \
        backup-verify restore service clean purge-data test crash-test soak-test check fmt clippy

all: help

help:
	@echo "LocalGarage v0.7.2 deployment ($(PLATFORM))"
	@echo ""
	@echo "  make build       Build the Rust release binaries"
	@echo "  make web-typecheck  Typecheck the web clients with Bun or Deno"
	@echo "  make web-build   Build the React desktop bundle (Bun preferred, Deno fallback)"
	@echo "  make init        Initialize the vault and mint an admin token"
	@echo "  make setup       Alias for make init"
	@echo "  make up          Build, initialize if needed, and start the node"
	@echo "  make run         Alias for make up"
	@echo "  make start       Alias for make up"
	@echo "  make serve       Start an existing vault without reinitializing it"
	@echo "  make token       Mint another user-scoped admin token"
	@echo "  make desktop     Build and serve the PC dashboard only"
	@echo "  make runtime-status  Show available Bun/Deno runtimes"
	@echo "  make desktop-memory PID=<pid>  Monitor frontend RSS and peak RSS"
	@echo "  make tunnel      Run a named Cloudflare Tunnel from $(TUNNEL_CONFIG)"
	@echo "  make drop        Create a Magic Drop link"
	@echo "  make status      Inspect the local vault"
	@echo "  make doctor      Show sanitized local diagnostics"
	@echo "  make backup-verify BUNDLE=...  Verify a backup bundle"
	@echo "  make restore BUNDLE=... TARGET=...  Restore into a new target directory"
	@echo "  make service     Generate an OS service definition"
	@echo "  make test        Run the workspace test suite"
	@echo "  make crash-test  Run the release crash-injection suite"
	@echo "  make soak-test   Run the extended deterministic restart suite"
	@echo "  make check       Run fmt check, Clippy, and web type checks"
	@echo "  make clean       Remove build artifacts only; vault data is preserved"
	@echo "  make purge-data  Explicitly delete the vault with CONFIRM=DELETE"
	@echo ""
	@echo "Examples:"
	@echo "  make up DATA_DIR=./vault ADMIN_USERNAME=admin"
	@echo "  make up DATA_DIR=./vault DESKTOP=0"
	@echo "  LG_DESKTOP=1 make up DATA_DIR=./vault  # React desktop on Termux"
	@echo "  make up DATA_DIR=./vault BACKUP_ROOT=E:/lg-backups"
	@echo "  make up DATA_DIR=./vault TLS=1"
	@echo "  make purge-data DATA_DIR=./vault CONFIRM=DELETE"

build:
	@echo "Building LocalGarage release binaries..."
	cargo build --workspace --release

web-typecheck:
	@echo "Checking web clients with the available JavaScript runtime..."
ifeq ($(OS),Windows_NT)
	@powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "$$ErrorActionPreference='Stop'; if (Get-Command bun -ErrorAction SilentlyContinue) { Push-Location web; try { bun install --frozen-lockfile; bun run typecheck } finally { Pop-Location } } elseif (Get-Command deno -ErrorAction SilentlyContinue) { Push-Location web; try { deno install; deno task typecheck } finally { Pop-Location } } else { throw 'Neither Bun nor Deno is installed.' }"
else
	@if command -v bun >/dev/null 2>&1; then \
		(cd web && bun install --frozen-lockfile && bun run typecheck); \
	elif command -v deno >/dev/null 2>&1; then \
		(cd web && deno install); \
		if uname -a 2>/dev/null | grep -qi android || [ -d /data/data/com.termux ]; then \
			echo "Android/Termux: TypeScript 7 native typecheck is unavailable; Vite build validation remains enabled."; \
		else \
			(cd web && deno task typecheck); \
		fi; \
	else \
		echo "Neither Bun nor Deno is installed." >&2; exit 1; \
	fi
endif

web-build: web-typecheck
	@echo "Building the React desktop bundle..."
ifeq ($(OS),Windows_NT)
	@powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "$$ErrorActionPreference='Stop'; if (Get-Command bun -ErrorAction SilentlyContinue) { Push-Location web; try { bun run desktop:build } finally { Pop-Location } } elseif (Get-Command deno -ErrorAction SilentlyContinue) { Push-Location web; try { deno task desktop:build } finally { Pop-Location } } else { throw 'Neither Bun nor Deno is installed.' }"
else
	@if command -v bun >/dev/null 2>&1; then (cd web && bun run desktop:build); elif command -v deno >/dev/null 2>&1; then (cd web && deno task desktop:build); else echo "Neither Bun nor Deno is installed." >&2; exit 1; fi
endif

runtime-status:
ifeq ($(OS),Windows_NT)
	@powershell.exe -NoProfile -Command "if (Get-Command bun -ErrorAction SilentlyContinue) { Write-Host ('Bun:  ' + (bun --version)) } else { Write-Host 'Bun:  unavailable' }; if (Get-Command deno -ErrorAction SilentlyContinue) { Write-Host ('Deno: ' + (deno --version | Select-Object -First 1)) } else { Write-Host 'Deno: unavailable' }"
else
	@printf 'Bun:  '; if command -v bun >/dev/null 2>&1; then bun --version; else echo unavailable; fi
	@printf 'Deno: '; if command -v deno >/dev/null 2>&1; then deno --version | sed -n '1p'; else echo unavailable; fi
endif

desktop-memory:
ifeq ($(OS),Windows_NT)
	@if "$(PID)"=="" (echo Set PID to the Bun or Deno desktop process ID. ^& exit /b 1)
	@powershell.exe -NoProfile -ExecutionPolicy Bypass -File scripts/memory-report.ps1 -ProcessId "$(PID)" -IntervalSeconds "$(if $(INTERVAL),$(INTERVAL),2)"
else
	@test -n "$(PID)" || (echo "Set PID to the Bun or Deno desktop process ID."; exit 1)
	@sh ./scripts/memory-report.sh "$(PID)" "$(if $(INTERVAL),$(INTERVAL),2)"
endif

# Fresh setup is intentionally delegated to a platform-native script. Both
# scripts generate a password in memory, pass it through stdin, mint an
# account-scoped token, and never persist either secret.
init: build
	@$(BOOTSTRAP) $(BOOTSTRAP_ARGS) $(SETUP_MODE) $(BIN_OPTION) "$(BIN_PATH)"

setup: init

token: build
	@$(BOOTSTRAP) $(BOOTSTRAP_ARGS) $(TOKEN_MODE) $(BIN_OPTION) "$(BIN_PATH)"

# Start an already initialized vault. `serve` does not mint credentials or
# start Bun, making it suitable for service supervisors.
serve: build
	@$(BOOTSTRAP) $(BOOTSTRAP_ARGS) $(START_MODE) $(NO_DESKTOP_MODE) $(BIN_OPTION) "$(BIN_PATH)"

# The one-command local deployment: build, initialize if needed, mint an
# admin token, optionally build/start the desktop UI, then keep the daemon in
# the foreground. Termux automatically falls back to the embedded /app UI.
up: build
	@$(BOOTSTRAP) $(BOOTSTRAP_ARGS) $(START_ALL_MODE) $(BIN_OPTION) "$(BIN_PATH)"

run: up

start: up

desktop: web-build
	@$(BOOTSTRAP) $(BOOTSTRAP_ARGS) $(DESKTOP_MODE) $(BIN_OPTION) "$(BIN_PATH)"

tunnel:
	@echo "Starting named Cloudflare Tunnel $(TUNNEL_NAME)..."
	@cloudflared tunnel --config "$(TUNNEL_CONFIG)" run "$(TUNNEL_NAME)"

ifeq ($(OS),Windows_NT)
drop: build
	@if not defined LG_TOKEN (echo Set LG_TOKEN in the environment; it is never stored by Makefile. & exit /b 1)
	@"$(BIN_PATH)" drop create "$(ENDPOINT)" --label "Mobile Drop" --prefix "inbox/" --expires-hours 24
else
drop: build
	@if [ -z "$${LG_TOKEN:-}" ]; then echo "Set LG_TOKEN in the environment; it is never stored by Makefile."; exit 1; fi
	@$(BIN_PATH) drop create "$(ENDPOINT)" --label "Mobile Drop" --prefix "inbox/" --expires-hours 24
endif

status: build
	@$(BIN_PATH) status "$(DATA_DIR)"

doctor: build
ifeq ($(JSON),1)
	@$(BIN_PATH) doctor "$(DATA_DIR)" --json
else
	@$(BIN_PATH) doctor "$(DATA_DIR)"
endif

backup-verify: build
ifeq ($(OS),Windows_NT)
	@if "$(BUNDLE)"=="" (echo Set BUNDLE to a backup bundle directory. & exit /b 1)
	@"$(BIN_PATH)" verify-backup "$(BUNDLE)"
else
	@test -n "$(BUNDLE)" || (echo "Set BUNDLE to a backup bundle directory."; exit 1)
	@$(BIN_PATH) verify-backup "$(BUNDLE)"
endif

restore: build
ifeq ($(OS),Windows_NT)
	@if "$(BUNDLE)"=="" (echo Set BUNDLE to a backup bundle directory. ^& exit /b 1)
	@if "$(TARGET)"=="" (echo Set TARGET to a new or empty restore directory. ^& exit /b 1)
	@"$(BIN_PATH)" restore "$(BUNDLE)" "$(TARGET)"
else
	@test -n "$(BUNDLE)" || (echo "Set BUNDLE to a backup bundle directory."; exit 1)
	@test -n "$(TARGET)" || (echo "Set TARGET to a new or empty restore directory."; exit 1)
	@$(BIN_PATH) restore "$(BUNDLE)" "$(TARGET)"
endif

ifeq ($(PLATFORM),Android/Termux)
service:
	@echo "Termux does not provide a durable service manager through LocalGarage."; echo "Use ./start-localgarage.sh with Termux:Boot or a supervisor such as termux-services."; exit 1
else
service: build
	@$(BIN_PATH) service generate "$(DATA_DIR)" --bind "$(BIND_ADDR)" --target $(SERVICE_TARGET)
endif

test:
	cargo test --workspace --no-fail-fast

crash-test:
	cargo test -p lg-testkit --profile crash

soak-test:
	cargo test -p lg-testkit --profile crash --test crash extended_deterministic_restart_soak -- --ignored

fmt:
	cargo fmt --all

clippy:
	cargo clippy --workspace --all-targets -- -D warnings

check:
	cargo fmt --all -- --check
	$(MAKE) clippy
	$(MAKE) web-typecheck

clean:
	cargo clean
ifeq ($(OS),Windows_NT)
	@if exist web/desktop-dist rmdir /s /q web/desktop-dist
else
	rm -rf -- web/desktop-dist
endif

purge-data:
ifeq ($(CONFIRM),DELETE)
	@echo "Deleting vault data at $(DATA_DIR)..."
ifeq ($(OS),Windows_NT)
	@if exist "$(DATA_DIR)" rmdir /s /q "$(DATA_DIR)"
else
	rm -rf -- "$(DATA_DIR)"
endif
else
	@echo "Refusing to delete data. Re-run with CONFIRM=DELETE."
	@exit 1
endif
