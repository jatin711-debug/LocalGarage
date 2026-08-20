use lg_sdk::{Client, ObjectMeta};
use reqwest::Client as HttpClient;
use serde::{Deserialize, Serialize};
use std::time::Instant;
use sysinfo::{Disks, System};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTab {
    Explorer = 0,
    Tools = 1,
    Metrics = 2,
    Launcher = 3,
    Reference = 4,
}

impl ActiveTab {
    pub fn next(self) -> Self {
        match self {
            Self::Explorer => Self::Tools,
            Self::Tools => Self::Metrics,
            Self::Metrics => Self::Launcher,
            Self::Launcher => Self::Reference,
            Self::Reference => Self::Explorer,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Explorer => Self::Reference,
            Self::Tools => Self::Explorer,
            Self::Metrics => Self::Tools,
            Self::Launcher => Self::Metrics,
            Self::Reference => Self::Launcher,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NodeHealth {
    pub status: String,
    pub role: String,
    pub primary_url: Option<String>,
    pub node_id: String,
    pub uptime_seconds: u64,
    pub next_lsn: u64,
    pub uploads_in_flight: usize,
    pub durability: String,
}

#[derive(Debug, Clone, Default)]
pub struct NodeMetrics {
    pub requests_total: u64,
    pub puts_total: u64,
    pub gets_total: u64,
    pub deletes_total: u64,
    pub bytes_in_total: u64,
    pub bytes_out_total: u64,
    pub active_sessions: u64,
}

#[derive(Debug, Clone, Default)]
pub struct SystemStats {
    pub total_memory: u64,
    pub used_memory: u64,
    pub process_memory: u64,
    pub disk_total: u64,
    pub disk_free: u64,
    pub cpu_usage: f32,
}

#[derive(Debug, Clone)]
pub struct ObjectItem {
    pub name: String,
    pub meta: Option<ObjectMeta>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Modal {
    None,
    Upload {
        file_path: String,
        object_name: String,
        focus_path: bool,
    },
    DeleteConfirm {
        object_name: String,
    },
    MintToken {
        label: String,
        minted_token: Option<String>,
    },
    P2pTicket {
        ticket_str: String,
    },
    NativeMount {
        endpoint: String,
        drive: String,
        command: String,
    },
    MagicDrop {
        label: String,
        prefix: String,
        drop_url: String,
    },
    Search {
        query: String,
    },
    Help,
}

#[derive(Debug, Clone)]
pub struct LauncherForm {
    pub data_dir: String,
    pub port: String,
    pub encryption: bool,
    pub passphrase: String,
    pub tls: bool,
    pub allow_anonymous: bool,
    pub auto_remote: bool,
    pub sync_follower: String,
    pub active_field: usize,
}

impl Default for LauncherForm {
    fn default() -> Self {
        Self {
            data_dir: "./my-storage".to_string(),
            port: "7700".to_string(),
            encryption: false,
            passphrase: "vault-secret-passphrase".to_string(),
            tls: false,
            allow_anonymous: true,
            auto_remote: false,
            sync_follower: "".to_string(),
            active_field: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CliDocItem {
    pub name: &'static str,
    pub summary: &'static str,
    pub syntax: &'static str,
    pub description: &'static str,
    pub flags: &'static [(&'static str, &'static str)],
    pub examples: &'static [&'static str],
}

pub struct App {
    pub endpoint: String,
    pub token: Option<String>,
    pub client: Option<Client>,
    pub active_tab: ActiveTab,
    pub health: Option<NodeHealth>,
    pub metrics: NodeMetrics,
    pub sys_stats: SystemStats,
    pub objects: Vec<ObjectItem>,
    pub selected_index: usize,
    pub selected_tool_index: usize,
    pub selected_doc_index: usize,
    pub search_filter: String,
    pub preview_content: Option<String>,
    pub modal: Modal,
    pub launcher: LauncherForm,
    pub status_message: Option<(String, bool, Instant)>,
    pub should_quit: bool,
    pub is_loading: bool,
    pub sys: System,
}

impl App {
    pub fn new(endpoint: String, token: Option<String>) -> Self {
        let client = Client::danger_insecure_tls(&endpoint, token.clone()).ok();
        let mut sys = System::new();
        sys.refresh_memory();
        sys.refresh_cpu_usage();

        Self {
            endpoint,
            token,
            client,
            active_tab: ActiveTab::Explorer,
            health: None,
            metrics: NodeMetrics::default(),
            sys_stats: SystemStats::default(),
            objects: Vec::new(),
            selected_index: 0,
            selected_tool_index: 0,
            selected_doc_index: 0,
            search_filter: String::new(),
            preview_content: None,
            modal: Modal::None,
            launcher: LauncherForm::default(),
            status_message: Some((
                "LocalGarage Cockpit Active. Press [?] for Keymap.".into(),
                false,
                Instant::now(),
            )),
            should_quit: false,
            is_loading: false,
            sys,
        }
    }

    pub fn set_status(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status_message = Some((msg.into(), is_error, Instant::now()));
    }

    pub fn total_stored_bytes(&self) -> u64 {
        self.objects
            .iter()
            .filter_map(|o| o.meta.as_ref().map(|m| m.size))
            .sum()
    }

    pub fn dedup_savings_bytes(&self) -> u64 {
        self.objects
            .iter()
            .filter_map(|o| {
                if let Some(m) = &o.meta {
                    if m.deduplicated {
                        Some(m.size)
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .sum()
    }

    pub fn filtered_objects(&self) -> Vec<(usize, &ObjectItem)> {
        self.objects
            .iter()
            .enumerate()
            .filter(|(_, obj)| {
                if self.search_filter.is_empty() {
                    true
                } else {
                    obj.name
                        .to_lowercase()
                        .contains(&self.search_filter.to_lowercase())
                }
            })
            .collect()
    }

    pub fn selected_object(&self) -> Option<&ObjectItem> {
        let filtered = self.filtered_objects();
        filtered.get(self.selected_index).map(|(_, obj)| *obj)
    }

    pub fn select_next(&mut self) {
        let count = self.filtered_objects().len();
        if count > 0 {
            if self.selected_index + 1 < count {
                self.selected_index += 1;
            } else {
                self.selected_index = 0;
            }
        }
    }

    pub fn select_prev(&mut self) {
        let count = self.filtered_objects().len();
        if count > 0 {
            if self.selected_index > 0 {
                self.selected_index -= 1;
            } else {
                self.selected_index = count - 1;
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct FreshData {
    pub health: Option<NodeHealth>,
    pub metrics_text: Option<String>,
    pub objects: Option<Vec<ObjectItem>>,
}

pub async fn fetch_remote_data(
    endpoint: &str,
    token: Option<&str>,
    client: Option<&lg_sdk::Client>,
) -> FreshData {
    let http = HttpClient::builder()
        .danger_accept_invalid_certs(true)
        .build()
        .unwrap_or_default();

    // 1. Fetch Health
    let health_url = format!("{}/v1/health", endpoint.trim_end_matches('/'));
    let mut req = http.get(&health_url);
    if let Some(t) = token {
        req = req.header("Authorization", format!("Bearer {t}"));
    }
    let health = if let Ok(resp) = req.send().await {
        resp.json::<NodeHealth>().await.ok()
    } else {
        None
    };

    // 2. Fetch Metrics
    let metrics_url = format!("{}/v1/metrics", endpoint.trim_end_matches('/'));
    let mut req = http.get(&metrics_url);
    if let Some(t) = token {
        req = req.header("Authorization", format!("Bearer {t}"));
    }
    let metrics_text = if let Ok(resp) = req.send().await {
        resp.text().await.ok()
    } else {
        None
    };

    // 3. Fetch Objects with inline metadata
    let mut objects = None;
    if let Some(client) = client {
        if let Ok(resp) = client.list("", None, None).await {
            let new_objects: Vec<ObjectItem> = if !resp.objects.is_empty() {
                resp.objects
                    .into_iter()
                    .map(|o| ObjectItem {
                        name: o.name.clone(),
                        meta: Some(lg_sdk::ObjectMeta {
                            name: o.name,
                            object_id: String::new(),
                            version: o.version,
                            size: o.size,
                            content_hash: o.content_hash,
                            lsn: 0,
                            deduplicated: false,
                        }),
                    })
                    .collect()
            } else {
                resp.names
                    .into_iter()
                    .map(|name| ObjectItem { name, meta: None })
                    .collect()
            };
            objects = Some(new_objects);
        }
    }

    FreshData {
        health,
        metrics_text,
        objects,
    }
}

impl App {
    pub fn apply_fresh_data(&mut self, data: FreshData) {
        if let Some(h) = data.health {
            self.health = Some(h);
        }
        if let Some(m) = data.metrics_text {
            self.parse_metrics(&m);
        }
        if let Some(objs) = data.objects {
            self.objects = objs;
            let filtered_len = self.filtered_objects().len();
            if self.selected_index >= filtered_len && filtered_len > 0 {
                self.selected_index = filtered_len - 1;
            }
        }

        // 4. Fetch Hardware System Stats (RAM, Disk, CPU)
        self.sys.refresh_memory();
        self.sys.refresh_cpu_usage();
        let disks = Disks::new_with_refreshed_list();

        let mut disk_total = 0;
        let mut disk_free = 0;
        for disk in disks.list() {
            disk_total += disk.total_space();
            disk_free += disk.available_space();
        }
        let pid = sysinfo::get_current_pid().ok();
        let process_memory = pid
            .and_then(|p| self.sys.process(p))
            .map(|p| p.memory())
            .unwrap_or(0);

        let cpu_pct = self.sys.global_cpu_usage();

        self.sys_stats = SystemStats {
            total_memory: self.sys.total_memory(),
            used_memory: self.sys.used_memory(),
            process_memory,
            disk_total,
            disk_free,
            cpu_usage: cpu_pct,
        };

        self.is_loading = false;
    }

    pub async fn refresh_data(&mut self) {
        self.is_loading = true;
        let data =
            fetch_remote_data(&self.endpoint, self.token.as_deref(), self.client.as_ref()).await;
        self.apply_fresh_data(data);
    }

    pub async fn fetch_preview(&mut self) {
        if let Some(obj) = self.selected_object() {
            let name = obj.name.clone();
            if let Some(client) = &self.client {
                // Fetch first 4KB for preview
                if let Ok(bytes) = client.get_range(&name, 0, Some(4096)).await {
                    if let Ok(text) = String::from_utf8(bytes.clone()) {
                        self.preview_content = Some(text);
                    } else {
                        self.preview_content =
                            Some(format!("<Binary data: {} bytes>", bytes.len()));
                    }
                }
            }
        }
    }

    fn parse_metrics(&mut self, text: &str) {
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            let mut parts = line.split_whitespace();
            if let (Some(key), Some(val)) = (parts.next(), parts.next()) {
                if let Ok(v) = val.parse::<u64>() {
                    match key {
                        "lg_requests_total" => self.metrics.requests_total = v,
                        "lg_puts_total" => self.metrics.puts_total = v,
                        "lg_gets_total" => self.metrics.gets_total = v,
                        "lg_deletes_total" => self.metrics.deletes_total = v,
                        "lg_bytes_in_total" => self.metrics.bytes_in_total = v,
                        "lg_bytes_out_total" => self.metrics.bytes_out_total = v,
                        "lg_active_sessions" => self.metrics.active_sessions = v,
                        _ => {}
                    }
                }
            }
        }
    }

    pub fn format_generated_cli(&self) -> String {
        let mut cmd = format!("lg serve {}", self.launcher.data_dir);
        if self.launcher.port != "7700" {
            cmd.push_str(&format!(" --bind 127.0.0.1:{}", self.launcher.port));
        }
        if self.launcher.encryption {
            cmd.push_str(&format!(" --passphrase \"{}\"", self.launcher.passphrase));
        }
        if self.launcher.allow_anonymous {
            cmd.push_str(" --allow-anonymous");
        }
        if self.launcher.tls {
            cmd.push_str(" --tls");
        }
        if self.launcher.auto_remote {
            cmd.push_str(" --auto-remote");
        }
        if !self.launcher.sync_follower.trim().is_empty() {
            cmd.push_str(&format!(
                " --sync-replication-to {}",
                self.launcher.sync_follower.trim()
            ));
        }
        cmd
    }
}

pub const CLI_DOCS: &[CliDocItem] = &[
    CliDocItem {
        name: "serve",
        summary: "Start LocalGarage storage daemon endpoint",
        syntax: "lg serve <DATA_DIR> [OPTIONS]",
        description: "Launches the HTTP storage daemon, initializes the journal, blob store, and derived index, and serves incoming API requests.",
        flags: &[
            ("--bind <ADDR>", "Socket address to listen on (default: 127.0.0.1:7700)"),
            ("--allow-anonymous", "Permit unauthenticated read/write requests without bearer tokens"),
            ("--tls", "Enable HTTPS encryption with automatic self-signed certificates"),
            ("--auto-remote", "Enable zero-config WAN remote access using UPnP & STUN"),
            ("--passphrase <PASS>", "Passphrase for zero-knowledge ChaCha20-Poly1305 at-rest encryption"),
            ("--key-file <PATH>", "Path to 32-byte raw/hex key file for at-rest encryption"),
            ("--sync-replication-to <URL>", "Target replica URL for zero-RPO synchronous 2-node replication"),
        ],
        examples: &[
            "lg serve ./my-storage --bind 127.0.0.1:7700 --allow-anonymous",
            "lg serve ./my-storage --passphrase 'super-secret-vault-key'",
            "lg serve ./my-storage --tls --auto-remote",
            "lg serve ./primary-data --sync-replication-to http://192.168.1.50:7700",
        ],
    },
    CliDocItem {
        name: "put",
        summary: "Upload a local file or stream into the storage node",
        syntax: "lg put <ENDPOINT> <OBJECT_KEY> <LOCAL_FILE> [OPTIONS]",
        description: "Streams and deduplicates bytes into content-addressed BLAKE3 chunk blobs and commits the object atomically to the journal.",
        flags: &[
            ("--token <TOKEN>", "Bearer authentication token for protected nodes"),
            ("--insecure", "Accept self-signed TLS certificates without validation"),
        ],
        examples: &[
            "lg put http://127.0.0.1:7700 docs/readme.md ./README.md",
            "lg put https://storage.local:7700 models/weights.bin ./weights.bin --token sec_abc123",
        ],
    },
    CliDocItem {
        name: "get",
        summary: "Download and stream an object from the node",
        syntax: "lg get <ENDPOINT> <OBJECT_KEY> [OPTIONS]",
        description: "Fetches chunk payloads, verifies every chunk hash against corruption, and reconstructs the original file stream.",
        flags: &[
            ("-o, --output <PATH>", "Local destination file path (default: stdout)"),
            ("--range <START-END>", "HTTP 206 partial byte range (e.g. 0-1048575 for first 1MB)"),
            ("--token <TOKEN>", "Bearer authentication token"),
        ],
        examples: &[
            "lg get http://127.0.0.1:7700 docs/readme.md -o ./downloaded.md",
            "lg get http://127.0.0.1:7700 videos/movie.mp4 --range 0-1048575 -o part1.mp4",
        ],
    },
    CliDocItem {
        name: "list",
        summary: "List stored objects with prefix filtering and pagination",
        syntax: "lg list <ENDPOINT> [OPTIONS]",
        description: "Queries the materialized SQLite index for object metadata, versions, sizes, and content hashes.",
        flags: &[
            ("--prefix <PREFIX>", "Filter keys starting with prefix (e.g. 'docs/')"),
            ("--limit <N>", "Maximum number of object keys to return (default: 1000)"),
            ("--after <KEY>", "Cursor for keyset pagination"),
        ],
        examples: &[
            "lg list http://127.0.0.1:7700",
            "lg list http://127.0.0.1:7700 --prefix photos/2026/ --limit 50",
        ],
    },
    CliDocItem {
        name: "pack",
        summary: "Consolidate small blobs into packfiles to save inodes",
        syntax: "lg pack <ENDPOINT> [OPTIONS]",
        description: "Scans for unreferenced or loose chunk blobs smaller than 256KB and appends them into consolidated .pack files, freeing filesystem inodes.",
        flags: &[
            ("--max-size <BYTES>", "Maximum blob size threshold in bytes (default: 262144)"),
            ("--token <TOKEN>", "Admin bearer authentication token"),
        ],
        examples: &[
            "lg pack http://127.0.0.1:7700",
            "lg pack https://storage.local:7700 --token admin_secret",
        ],
    },
    CliDocItem {
        name: "scrub",
        summary: "Cryptographic bitrot verification across all disk chunks",
        syntax: "lg scrub <DATA_DIR> [OPTIONS]",
        description: "Reads every immutable chunk in blobs/, computes its BLAKE3 hash, and flags or self-heals corrupted payloads.",
        flags: &[
            ("--repair-from <URL>", "Primary node URL to stream missing/corrupt chunks from"),
        ],
        examples: &[
            "lg scrub ./my-storage",
            "lg scrub ./replica-storage --repair-from http://192.168.1.10:7700",
        ],
    },
    CliDocItem {
        name: "gc",
        summary: "Reclaim unreferenced tombstoned chunk payloads",
        syntax: "lg gc <DATA_DIR> [OPTIONS]",
        description: "Scans the tombstone table for deleted objects past their grace retention window and atomically unlinks chunk blobs.",
        flags: &[
            ("--grace-period-secs <SECS>", "Minimum tombstone age before unlinking (default: 86400)"),
            ("--dry-run", "Preview reclaimed bytes without deleting files"),
        ],
        examples: &[
            "lg gc ./my-storage",
            "lg gc ./my-storage --grace-period-secs 3600 --dry-run",
        ],
    },
    CliDocItem {
        name: "compact",
        summary: "Copy-forward live journal records and reclaim space",
        syntax: "lg compact <DATA_DIR> [OPTIONS]",
        description: "Iterates through closed journal segments, copies live object manifests into new segments, and deletes obsolete log segments.",
        flags: &[
            ("--dry-run", "Report estimated space savings without compacting"),
        ],
        examples: &[
            "lg compact ./my-storage",
        ],
    },
    CliDocItem {
        name: "token",
        summary: "Mint and manage cryptographic bearer access tokens",
        syntax: "lg token <SUBCOMMAND> <DATA_DIR> [ARGS]",
        description: "Creates, lists, or revokes HMAC-SHA256 authenticated bearer tokens stored in the node's SQLite database.",
        flags: &[
            ("mint <PATH> <LABEL>", "Mint a new token with label"),
            ("list <PATH>", "List all active tokens and creation dates"),
            ("revoke <PATH> <ID>", "Revoke a token by ID"),
        ],
        examples: &[
            "lg token mint ./my-storage \"backup-agent\"",
            "lg token list ./my-storage",
        ],
    },
    CliDocItem {
        name: "p2p",
        summary: "Peer-to-peer WAN replication with ticket exchange",
        syntax: "lg p2p <SUBCOMMAND> [ARGS]",
        description: "Generates self-contained lg-ticket:// tokens and synchronizes databases directly across the Internet without static IP configuration.",
        flags: &[
            ("ticket <URL>", "Generate a portable WAN ticket for this node"),
            ("sync <LOCAL_URL> <TICKET>", "Replicate all objects from remote ticket peer"),
        ],
        examples: &[
            "lg p2p ticket http://127.0.0.1:7700",
            "lg p2p sync http://127.0.0.1:7701 lg-ticket://node-a@198.51.100.2:7700",
        ],
    },
    CliDocItem {
        name: "mount",
        summary: "Mount LocalGarage bucket as a native Windows Drive or Unix VFS",
        syntax: "lg mount <ENDPOINT> <MOUNT_POINT> [OPTIONS]",
        description: "Exposes LocalGarage objects as a native Windows Drive (e.g. Z:) or local directory tree with RFC 4918 WebDAV loopback and streaming HTTP 206 chunk range reads.",
        flags: &[
            ("--read-only", "Mount in read-only mode (prevents file modification/deletion)"),
            ("--token <TOKEN>", "Bearer authentication token for secured nodes"),
            ("--insecure", "Accept self-signed TLS certificates without validation"),
        ],
        examples: &[
            "lg mount http://127.0.0.1:7700 Z:",
            "lg mount http://127.0.0.1:7700 ./mnt/storage",
            "lg mount https://backup.node:7700 Z: --token sec_abc123 --read-only",
        ],
    },
    CliDocItem {
        name: "drop",
        summary: "Create expiring web upload link for mobile photo/file drops",
        syntax: "lg drop <SUBCOMMAND> [OPTIONS]",
        description: "Mints an ephemeral Magic Drop capability link that recipients can open on mobile browsers (iOS/Android) or desktop to pick and stream gallery photos directly into your vault.",
        flags: &[
            ("create [ENDPOINT]", "Mint a new Magic Drop link (defaults to 24h expiration)"),
            ("--label <NAME>", "Human-readable album title (e.g. 'Vacation Photos')"),
            ("--prefix <DIR>", "Target destination folder inside vault (default: 'drops/')"),
            ("--expires-hours <N>", "Expiration time in hours (default: 24)"),
            ("--max-gb <GB>", "Optional upload quota limit in gigabytes"),
            ("list [ENDPOINT]", "List all active Magic Drop links"),
        ],
        examples: &[
            "lg drop create --label \"Wedding Photos\" --prefix \"drops/wedding/\" --expires-hours 48",
            "lg drop create --max-gb 10.0",
            "lg drop list",
        ],
    },
    CliDocItem {
        name: "service",
        summary: "Manage background system service / daemon",
        syntax: "lg service <SUBCOMMAND> [ARGS]",
        description: "Installs, starts, stops, or uninstalls LocalGarage as a background Windows Service or systemd unit.",
        flags: &[
            ("install <DATA_DIR>", "Register daemon as a persistent OS service"),
            ("start", "Start installed background service"),
            ("stop", "Stop running background service"),
            ("uninstall", "Unregister service from operating system"),
        ],
        examples: &[
            "lg service install C:\\LocalGarageData --bind 0.0.0.0:7700",
            "lg service start",
        ],
    },
];
