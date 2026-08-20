# LocalGarage Automation Makefile
# Supports Linux, macOS, Android (Termux), and Windows

.PHONY: all help build init token serve drop tunnel setup status clean

# Default configuration variables
DATA_DIR     ?= data
PORT         ?= 7700
BIND_ADDR    ?= 0.0.0.0:$(PORT)
ENDPOINT     ?= http://127.0.0.1:$(PORT)
PASSPHRASE   ?= secret
TOKEN_LABEL  ?= admin
DROP_PREFIX  ?= inbox/
DROP_HOURS   ?= 87600

# OS and Binary Detection
ifeq ($(OS),Windows_NT)
    DETECTED_OS := Windows
    BIN_PATH    := target/release/lg.exe
    RM_CMD      := if exist $(DATA_DIR) rmdir /s /q $(DATA_DIR)
else
    UNAME_O := $(shell uname -o 2>/dev/null)
    ifeq ($(UNAME_O),Android)
        DETECTED_OS := Android
    else
        DETECTED_OS := Linux
    endif
    BIN_PATH    := target/release/lg
    RM_CMD      := rm -rf $(DATA_DIR)
endif

# Default target
all: help

help:
	@echo "========================================================================"
	@echo "LocalGarage v0.5.0 - Automation Makefile (Platform: $(DETECTED_OS))"
	@echo "========================================================================"
	@echo "Available commands:"
	@echo "  make build       - Build release binaries with cargo"
	@echo "  make init        - Initialize data directory ($(DATA_DIR))"
	@echo "  make token       - Mint an admin bearer token"
	@echo "  make serve       - Start LocalGarage daemon (port $(PORT), anonymous=true, passphrase='$(PASSPHRASE)')"
	@echo "  make drop        - Generate a Magic Drop upload link"
	@echo "  make tunnel      - Start Cloudflare Tunnel to $(ENDPOINT)"
	@echo "  make setup       - One-step automated build + init + token mint"
	@echo "  make status      - Inspect data directory status and LSN"
	@echo "  make clean       - Remove $(DATA_DIR) data directory"
	@echo "========================================================================"

# 1. Build release binaries
build:
	@echo "[*] Building LocalGarage release binaries on $(DETECTED_OS)..."
	cargo build --workspace --release

# 2. Initialize data directory
init:
	@echo "[*] Initializing storage in $(DATA_DIR)..."
	@$(BIN_PATH) init $(DATA_DIR)

# 3. Mint Admin Bearer Token
token:
	@echo "[*] Minting '$(TOKEN_LABEL)' bearer token for $(DATA_DIR)..."
	@$(BIN_PATH) token mint $(DATA_DIR) $(TOKEN_LABEL)

# 4. Start LocalGarage Storage Server
# - Bind: 0.0.0.0:7700
# - Allow Anonymous: true
# - TLS: disabled (handled by Cloudflare tunnel)
# - Passphrase: "secret"
serve:
	@echo "========================================================================"
	@echo "[*] Starting LocalGarage Daemon on $(BIND_ADDR)"
	@echo "    - Platform:        $(DETECTED_OS)"
	@echo "    - Data Directory:  $(DATA_DIR)"
	@echo "    - TLS:             Disabled (Plain HTTP for Cloudflare/LAN)"
	@echo "    - Allow Anonymous: Enabled"
	@echo "    - Passphrase:      $(PASSPHRASE)"
	@echo "========================================================================"
	@$(BIN_PATH) serve $(DATA_DIR) --bind $(BIND_ADDR) --allow-anonymous --passphrase "$(PASSPHRASE)"

# 5. Generate a Magic Drop upload link
drop:
	@echo "[*] Generating Magic Drop link on $(ENDPOINT)..."
	@$(BIN_PATH) drop create $(ENDPOINT) --label "Mobile Drop" --prefix "$(DROP_PREFIX)" --expires-hours $(DROP_HOURS)

# 6. Start Cloudflare Tunnel (Run in second terminal)
tunnel:
	@echo "[*] Launching Cloudflare Tunnel forwarding to $(ENDPOINT)..."
	cloudflared tunnel --url $(ENDPOINT)

# 7. One-step full setup
setup: build init token
	@echo ""
	@echo "========================================================================"
	@echo "[✓] LocalGarage setup complete on $(DETECTED_OS)!"
	@echo "    Run 'make serve' to start storage daemon."
	@echo "    Run 'make tunnel' in a second terminal to share over public internet."
	@echo "========================================================================"

# 8. Check status
status:
	@$(BIN_PATH) status $(DATA_DIR)

# 9. Clean data
clean:
	@echo "[!] Cleaning $(DATA_DIR)..."
	$(RM_CMD)
