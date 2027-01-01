use lg_sdk::{Client, ObjectMeta};
use reqwest::Client as HttpClient;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::time::{Duration, Instant};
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

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct DiagnosticSnapshot {
    pub status: String,
    pub next_lsn: u64,
    pub journal_segments: u64,
    pub journal_bytes: u64,
    pub recovery_state: String,
    pub journal_truncated: bool,
    pub recovery_records_applied: u64,
    pub physical_capacity_bytes: u64,
    pub physical_used_bytes: u64,
    pub physical_available_bytes: u64,
    pub corrupt_payloads: u64,
    pub stray_payloads: u64,
    /// `None` until a first scrub has finished.
    #[serde(default)]
    pub last_scrub_unix_ms: Option<u64>,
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

/// Persistent host telemetry collector that avoids re-enumerating every
/// process and mount on each tick.
pub struct SystemCollector {
    system: System,
    disks: Disks,
    pid: Option<sysinfo::Pid>,
}

impl Default for SystemCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemCollector {
    pub fn new() -> Self {
        let mut system = System::new();
        system.refresh_memory();
        system.refresh_cpu_usage();
        let pid = sysinfo::get_current_pid().ok();
        if let Some(pid) = pid {
            system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), false);
        }
        let disks = Disks::new_with_refreshed_list();
        Self { system, disks, pid }
    }

    pub fn collect(&mut self) -> SystemStats {
        self.system.refresh_memory();
        self.system.refresh_cpu_usage();
        if let Some(pid) = self.pid {
            self.system
                .refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), false);
        }
        self.disks.refresh(false);
        let (disk_total, disk_free) =
            self.disks
                .list()
                .iter()
                .fold((0u64, 0u64), |(total, free), disk| {
                    (
                        total.saturating_add(disk.total_space()),
                        free.saturating_add(disk.available_space()),
                    )
                });
        let process_memory = self
            .pid
            .and_then(|pid| self.system.process(pid))
            .map(|process| process.memory())
            .unwrap_or(0);

        SystemStats {
            total_memory: self.system.total_memory(),
            used_memory: self.system.used_memory(),
            process_memory,
            disk_total,
            disk_free,
            cpu_usage: self.system.global_cpu_usage(),
        }
    }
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
    Guide {
        title: String,
        body: String,
        copy_text: Option<String>,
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
            tls: true,
            allow_anonymous: false,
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
    pub http: HttpClient,
    pub active_tab: ActiveTab,
    pub health: Option<NodeHealth>,
    pub diagnostics: Option<DiagnosticSnapshot>,
    /// `None` until a token that may read them has fetched them.
    pub metrics: Option<NodeMetrics>,
    pub sys_stats: SystemStats,
    pub objects: Vec<ObjectItem>,
    /// More objects exist than the explorer loaded.
    pub objects_truncated: bool,
    /// `next_lsn` at which `objects` was last fetched; avoids re-listing on idle polls.
    pub last_objects_lsn: Option<u64>,
    pub selected_index: usize,
    pub selected_tool_index: usize,
    pub selected_doc_index: usize,
    pub search_filter: String,
    pub search_filter_lower: String,
    pub visible_indices: Vec<usize>,
    pub preview_content: Option<String>,
    pub modal: Modal,
    pub launcher: LauncherForm,
    pub status_message: Option<(String, bool, Instant)>,
    pub should_quit: bool,
    pub is_loading: bool,
    pub refresh_in_flight: bool,
    pub operation_in_flight: bool,
    /// Until when a second [G] collects: set by a successful GC preview.
    pub gc_confirm_until: Option<Instant>,
    pub last_success: Option<Instant>,
    pub last_error: Option<String>,
    pub consecutive_failures: u32,
    pub last_refresh_latency: Option<Duration>,
    pub latency_history: VecDeque<u64>,
    pub request_history: VecDeque<u64>,
}

impl App {
    pub fn new(endpoint: String, token: Option<String>, http: HttpClient) -> anyhow::Result<Self> {
        let client = Some(Client::with_http_client(
            endpoint.clone(),
            token.clone(),
            http.clone(),
        )?);

        Ok(Self {
            endpoint,
            token,
            client,
            http,
            active_tab: ActiveTab::Explorer,
            health: None,
            diagnostics: None,
            metrics: None,
            sys_stats: SystemStats::default(),
            objects: Vec::new(),
            objects_truncated: false,
            last_objects_lsn: None,
            selected_index: 0,
            selected_tool_index: 0,
            selected_doc_index: 0,
            search_filter: String::new(),
            search_filter_lower: String::new(),
            visible_indices: Vec::new(),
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
            refresh_in_flight: false,
            operation_in_flight: false,
            gc_confirm_until: None,
            last_success: None,
            last_error: None,
            consecutive_failures: 0,
            last_refresh_latency: None,
            latency_history: VecDeque::with_capacity(60),
            request_history: VecDeque::with_capacity(60),
        })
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

    pub fn rebuild_visible_indices(&mut self) {
        self.search_filter_lower = self.search_filter.to_lowercase();
        let needle = self.search_filter_lower.as_str();
        let ascii_needle = needle.is_ascii();
        self.visible_indices = self
            .objects
            .iter()
            .enumerate()
            .filter_map(|(index, object)| {
                let matched = if needle.is_empty() {
                    true
                } else if ascii_needle && object.name.is_ascii() {
                    contains_ignore_ascii_case(&object.name, needle)
                } else {
                    object.name.to_lowercase().contains(needle)
                };
                matched.then_some(index)
            })
            .collect();
        self.selected_index = self
            .selected_index
            .min(self.visible_indices.len().saturating_sub(1));
    }

    pub fn visible_object_indices(&self) -> &[usize] {
        &self.visible_indices
    }

    pub fn selected_object(&self) -> Option<&ObjectItem> {
        self.visible_indices
            .get(self.selected_index)
            .and_then(|index| self.objects.get(*index))
    }

    pub fn select_next(&mut self) {
        let count = self.visible_indices.len();
        if count > 0 {
            if self.selected_index + 1 < count {
                self.selected_index += 1;
            } else {
                self.selected_index = 0;
            }
        }
    }

    pub fn select_prev(&mut self) {
        let count = self.visible_indices.len();
        if count > 0 {
            if self.selected_index > 0 {
                self.selected_index -= 1;
            } else {
                self.selected_index = count - 1;
            }
        }
    }
}

fn contains_ignore_ascii_case(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| {
        w.iter()
            .zip(n.iter())
            .all(|(&a, &b)| a.to_ascii_lowercase() == b)
    })
}

#[derive(Debug, Clone)]
pub struct FreshData {
    pub health: Option<NodeHealth>,
    pub diagnostics: Option<DiagnosticSnapshot>,
    pub metrics_text: Option<String>,
    pub objects: Option<Vec<ObjectItem>>,
    /// The listing stopped at [`MAX_EXPLORER_OBJECTS`] with more remaining.
    pub objects_truncated: bool,
    pub objects_lsn: Option<u64>,
    pub error: Option<String>,
    pub latency: Duration,
}

/// Page size for the explorer listing.
pub const EXPLORER_PAGE_SIZE: usize = 1_000;

/// Most objects the explorer loads per refresh. Refreshes repeat every few
/// seconds, so a very large namespace is shown truncated (and flagged) rather
/// than re-listed in full each time.
pub const MAX_EXPLORER_OBJECTS: usize = 10_000;

/// List objects for the explorer, following the cursor until the listing is
/// exhausted or `cap` objects are loaded. Returns the objects and whether more
/// remain.
pub async fn list_explorer_objects(
    client: &Client,
    page_size: usize,
    cap: usize,
) -> anyhow::Result<(Vec<ObjectItem>, bool)> {
    let mut objects = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let remaining = cap.saturating_sub(objects.len());
        if remaining == 0 {
            return Ok((objects, true));
        }
        let resp = client
            .list("", after.as_deref(), Some(page_size.min(remaining).max(1)))
            .await?;
        if !resp.objects.is_empty() {
            objects.extend(resp.objects.into_iter().map(|object| ObjectItem {
                name: object.name.clone(),
                meta: Some(ObjectMeta {
                    name: object.name,
                    object_id: String::new(),
                    version: object.version,
                    size: object.size,
                    content_hash: object.content_hash,
                    mime_type: object.mime_type,
                    lsn: 0,
                    deduplicated: false,
                    created_at_unix_ms: object.created_at_unix_ms,
                }),
            }));
        } else {
            objects.extend(
                resp.names
                    .into_iter()
                    .map(|name| ObjectItem { name, meta: None }),
            );
        }
        match resp.next_after {
            Some(next) if after.as_deref() == Some(next.as_str()) => {
                anyhow::bail!("the server repeated a listing cursor");
            }
            Some(next) => after = Some(next),
            None => return Ok((objects, false)),
        }
    }
}

const POLL_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn fetch_remote_data(
    endpoint: &str,
    token: Option<&str>,
    client: Option<&lg_sdk::Client>,
    http: &HttpClient,
    last_objects_lsn: Option<u64>,
) -> FreshData {
    let started = Instant::now();
    let health_url = format!("{}/v1/health", endpoint.trim_end_matches('/'));
    let metrics_url = format!("{}/v1/metrics", endpoint.trim_end_matches('/'));
    let diagnostics_url = format!("{}/v1/system/diagnostics", endpoint.trim_end_matches('/'));
    let auth = token.map(|value| format!("Bearer {value}"));
    let health_request = async {
        let mut request = http.get(&health_url).timeout(POLL_TIMEOUT);
        if let Some(value) = &auth {
            request = request.header("Authorization", value);
        }
        request
            .send()
            .await?
            .error_for_status()?
            .json::<NodeHealth>()
            .await
    };
    let metrics_request = async {
        let mut request = http.get(&metrics_url).timeout(POLL_TIMEOUT);
        if let Some(value) = &auth {
            request = request.header("Authorization", value);
        }
        let response = request.send().await?;
        // Like diagnostics, metrics are administrator-only.
        if response.status() == reqwest::StatusCode::FORBIDDEN {
            return Ok(None);
        }
        response.error_for_status()?.text().await.map(Some)
    };
    let diagnostics_request = async {
        let mut request = http.get(&diagnostics_url).timeout(POLL_TIMEOUT);
        if let Some(value) = &auth {
            request = request.header("Authorization", value);
        }
        request
            .send()
            .await?
            .error_for_status()?
            .json::<DiagnosticSnapshot>()
            .await
    };

    let (health_result, metrics_result, diagnostics_result) =
        tokio::join!(health_request, metrics_request, diagnostics_request);
    let mut failures = Vec::new();
    let health = match health_result {
        Ok(value) => Some(value),
        Err(error) => {
            failures.push(format!("health: {error}"));
            None
        }
    };
    let metrics_text = match metrics_result {
        Ok(value) => value,
        Err(error) => {
            failures.push(format!("metrics: {error}"));
            None
        }
    };
    // Detailed diagnostics are administrator-only; ordinary operator tokens
    // should not appear degraded merely because this panel is unavailable.
    let diagnostics = diagnostics_result.ok();

    let current_lsn = health.as_ref().map(|h| h.next_lsn);
    let should_list = match (last_objects_lsn, current_lsn) {
        (Some(prev), Some(curr)) => prev != curr,
        _ => true,
    };

    let (objects, objects_truncated, objects_lsn) = if should_list {
        match client {
            Some(client) => {
                match list_explorer_objects(client, EXPLORER_PAGE_SIZE, MAX_EXPLORER_OBJECTS).await
                {
                    Ok((value, truncated)) => (Some(value), truncated, current_lsn),
                    Err(error) => {
                        failures.push(format!("objects: {error}"));
                        (None, false, None)
                    }
                }
            }
            None => {
                failures.push("objects: client is not configured".to_string());
                (None, false, None)
            }
        }
    } else {
        (None, false, last_objects_lsn)
    };

    FreshData {
        health,
        diagnostics,
        metrics_text,
        objects,
        objects_truncated,
        objects_lsn,
        error: (!failures.is_empty()).then(|| failures.join("; ")),
        latency: started.elapsed(),
    }
}

impl App {
    pub fn apply_fresh_data(&mut self, data: FreshData) {
        self.last_refresh_latency = Some(data.latency);
        push_history(&mut self.latency_history, data.latency.as_millis() as u64);
        if let Some(h) = data.health {
            self.health = Some(h);
        }
        if let Some(diagnostics) = data.diagnostics {
            self.diagnostics = Some(diagnostics);
        }
        if let Some(m) = data.metrics_text {
            self.parse_metrics(&m);
        }
        if let Some(objs) = data.objects {
            self.objects = objs;
            self.objects_truncated = data.objects_truncated;
            self.last_objects_lsn = data.objects_lsn;
            self.rebuild_visible_indices();
        }
        self.is_loading = false;
        self.refresh_in_flight = false;
        if let Some(error) = data.error {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            self.last_error = Some(error);
        } else {
            self.consecutive_failures = 0;
            self.last_error = None;
            self.last_success = Some(Instant::now());
            if let Some(metrics) = &self.metrics {
                push_history(&mut self.request_history, metrics.requests_total);
            }
        }
    }

    pub fn parse_metrics(&mut self, text: &str) {
        let metrics = self.metrics.get_or_insert_default();
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            let mut parts = line.split_whitespace();
            if let (Some(key), Some(val)) = (parts.next(), parts.next()) {
                if let Ok(v) = val.parse::<u64>() {
                    // The daemon labels every sample with its node ID.
                    match key.split('{').next().unwrap_or(key) {
                        "lg_requests_total" => metrics.requests_total = v,
                        "lg_puts_total" => metrics.puts_total = v,
                        "lg_gets_total" => metrics.gets_total = v,
                        "lg_deletes_total" => metrics.deletes_total = v,
                        "lg_bytes_in_total" => metrics.bytes_in_total = v,
                        "lg_bytes_out_total" => metrics.bytes_out_total = v,
                        "lg_active_sessions" => metrics.active_sessions = v,
                        _ => {}
                    }
                }
            }
        }
    }

    pub fn connection_label(&self) -> (&'static str, ratatui::style::Color) {
        if self.refresh_in_flight && self.health.is_none() {
            ("CONNECTING", ratatui::style::Color::Yellow)
        } else if self.last_error.is_some() && self.health.is_none() {
            ("OFFLINE", ratatui::style::Color::Red)
        } else if self.last_error.is_some() {
            ("DEGRADED", ratatui::style::Color::Yellow)
        } else {
            ("ONLINE", ratatui::style::Color::Green)
        }
    }

    pub fn format_generated_cli(&self) -> String {
        let mut cmd = format!("lg serve {}", self.launcher.data_dir);
        if self.launcher.port != "7700" {
            cmd.push_str(&format!(" --bind 127.0.0.1:{}", self.launcher.port));
        }
        if self.launcher.encryption {
            // Not a passphrase: everybody on the machine can read the
            // arguments of a program, and here it would be on the screen too.
            cmd.push_str(" --key-file <KEY_FILE>");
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

fn push_history(history: &mut VecDeque<u64>, value: u64) {
    history.push_back(value);
    trim_history(history);
}

fn trim_history(history: &mut VecDeque<u64>) {
    while history.len() > 60 {
        history.pop_front();
    }
}

#[derive(Debug, Clone, Copy)]
pub enum AdminOperation {
    Pack,
    Scrub,
    /// Garbage collection: a preview unless `apply`.
    Gc {
        apply: bool,
    },
    Compact,
}

impl AdminOperation {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pack => "pack",
            Self::Scrub => "scrub",
            Self::Gc { .. } => "gc",
            Self::Compact => "compact",
        }
    }
}

/// How long after a garbage-collection preview a second [G] collects.
pub const GC_CONFIRM_WINDOW: Duration = Duration::from_secs(60);

/// Execute one authenticated maintenance operation through the shared TUI
/// transport. Errors include the daemon response body so operators can act on
/// authorization, follower, or durability failures without guessing.
pub async fn run_admin_operation(
    http: &HttpClient,
    endpoint: &str,
    token: Option<&str>,
    operation: AdminOperation,
) -> anyhow::Result<String> {
    let path = format!(
        "{}/v1/system/{}",
        endpoint.trim_end_matches('/'),
        operation.label()
    );
    let mut request = http.post(path);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    match operation {
        AdminOperation::Scrub => {}
        AdminOperation::Gc { apply } => {
            request = request.json(&serde_json::json!({ "apply": apply }))
        }
        _ => request = request.json(&serde_json::json!({})),
    }
    let response = request.send().await?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!(
            "{} failed with HTTP {status}: {}",
            operation.label(),
            truncate(&body, 240)
        );
    }
    Ok(summarize_admin_result(operation, &body))
}

fn summarize_admin_result(operation: AdminOperation, body: &str) -> String {
    let value = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
    match operation {
        AdminOperation::Pack => format!(
            "Packed {} blobs ({} bytes) into {} pack(s)",
            value
                .get("blobs_packed")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            value
                .get("bytes_packed")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            value
                .get("packs_created")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
        ),
        AdminOperation::Scrub => format!(
            "Scrub checked {} loose + {} packed blobs; corrupt loose={} packed={} strays={}",
            value
                .get("blobs_checked")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            value
                .get("packed_blobs_checked")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            value
                .get("corrupt")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len),
            value
                .get("packed_corrupt")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len),
            value
                .get("strays")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len)
        ),
        AdminOperation::Gc { apply: false } => format!(
            "GC preview: would claim {} chunks and remove {} loose + {} packed blobs. Press [G] again within {}s to collect",
            value
                .get("chunks_claimed")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            value
                .get("blobs_removed")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            value
                .get("packed_blobs_removed")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            GC_CONFIRM_WINDOW.as_secs()
        ),
        AdminOperation::Gc { apply: true } => format!(
            "GC claimed {} chunks; removed {} loose + {} packed blobs",
            value
                .get("chunks_claimed")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            value
                .get("blobs_removed")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            value
                .get("packed_blobs_removed")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
        ),
        AdminOperation::Compact => format!(
            "Compacted {} segment(s), copied {} record(s), reclaimed {} bytes",
            value
                .get("segments_compacted")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            value
                .get("records_copied")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            value
                .get("bytes_reclaimed")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
        ),
    }
}

fn truncate(value: &str, max_chars: usize) -> String {
    let mut result = value.chars().take(max_chars).collect::<String>();
    if value.chars().count() > max_chars {
        result.push('…');
    }
    result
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
            ("--auto-remote", "Inspect UPnP/STUN connectivity and print a safe LAN URI"),
            ("--passphrase <PASS>", "Passphrase for at-rest encryption. Others on the machine can read it here; LG_PASSPHRASE or --key-file hide it"),
            ("--key-file <PATH>", "File with the key for at-rest encryption: 64 hex digits, a passphrase, or 32 raw bytes"),
            ("--sync-replication-to <URL>", "Target replica URL for zero-RPO synchronous 2-node replication"),
        ],
        examples: &[
            "lg serve ./my-storage --bind 127.0.0.1:7700 --allow-anonymous",
            "lg serve ./my-storage --key-file /etc/localgarage/vault.key",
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
        syntax: "lg get <ENDPOINT> <OBJECT_KEY> <LOCAL_FILE> [OPTIONS]",
        description: "Downloads an object to a hidden sibling file, checks its length and BLAKE3 hash, and only then renames it over the destination. A failed download never touches the destination.",
        flags: &[
            ("--token <TOKEN>", "Bearer authentication token"),
            ("--insecure", "Accept self-signed TLS certificates without validation"),
            ("--ca-cert <PATH>", "Trust a private CA certificate (PEM)"),
        ],
        examples: &[
            "lg get http://127.0.0.1:7700 docs/readme.md ./downloaded.md",
        ],
    },
    CliDocItem {
        name: "list",
        summary: "List stored objects with prefix filtering and pagination",
        syntax: "lg list <ENDPOINT> [OPTIONS]",
        description: "Lists live object names, following the daemon's pagination cursor to the end.",
        flags: &[
            ("--prefix <PREFIX>", "Filter keys starting with prefix (e.g. 'docs/')"),
            ("--token <TOKEN>", "Bearer authentication token"),
            ("--insecure", "Accept self-signed TLS certificates without validation"),
        ],
        examples: &[
            "lg list http://127.0.0.1:7700",
            "lg list http://127.0.0.1:7700 --prefix photos/2026/ --limit 50",
        ],
    },
    CliDocItem {
        name: "pack",
        summary: "Consolidate small blobs into packfiles to save inodes",
        syntax: "lg pack <DATA_DIR> [OPTIONS]",
        description: "Moves loose chunk blobs smaller than the threshold into append-only .pack files, freeing filesystem inodes. Run it with the daemon stopped, or use the TUI's [P] action against a running node.",
        flags: &[
            ("--max-size <BYTES>", "Maximum blob size threshold in bytes (default: 262144)"),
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
        description: "Reads every loose and packed chunk and inline body, checks each against its BLAKE3 hash, and reports missing, damaged and stray payloads. It repairs nothing, and exits non-zero when it finds a problem.",
        flags: &[],
        examples: &[
            "lg scrub ./my-storage",
        ],
    },
    CliDocItem {
        name: "gc",
        summary: "Reclaim unreferenced tombstoned chunk payloads",
        syntax: "lg gc <DATA_DIR> [OPTIONS]",
        description: "Reports the unreferenced chunks past their grace period (30 days by default) that a collection would remove. Nothing is removed without --apply.",
        flags: &[
            ("--apply", "Remove what the preview reports"),
        ],
        examples: &[
            "lg gc ./my-storage",
            "lg gc ./my-storage --apply",
        ],
    },
    CliDocItem {
        name: "compact",
        summary: "Copy-forward live journal records and reclaim space",
        syntax: "lg compact <DATA_DIR> [OPTIONS]",
        description: "Copies the live records of old closed journal segments forward into new segments, then removes the old segments. A checkpoint is written first, and the retention floor keeps the newest history.",
        flags: &[
            ("--older-than-secs <SECS>", "Only compact segments older than this (default: 86400)"),
        ],
        examples: &[
            "lg compact ./my-storage",
            "lg compact ./my-storage --older-than-secs 604800",
        ],
    },
    CliDocItem {
        name: "token",
        summary: "Mint and manage cryptographic bearer access tokens",
        syntax: "lg token <SUBCOMMAND> <URL|DATA_DIR> [ARGS]",
        description: "Mints, lists, or revokes node bearer tokens. Only a token's hash is kept, in the journal; the secret is shown once. Give the URL of a running node, or the data directory of a stopped one.",
        flags: &[
            ("mint <TARGET> <LABEL>", "Mint a new token with a label (--user for one account, --replication, --replication-push)"),
            ("list <TARGET>", "List tokens without their secrets"),
            ("revoke <TARGET> <LABEL|ID>", "Revoke a token; on a running node it stops working at once"),
        ],
        examples: &[
            "lg token mint http://127.0.0.1:7700 \"backup-agent\"",
            "lg token list ./my-storage",
        ],
    },
    CliDocItem {
        name: "p2p",
        summary: "Peer-to-peer WAN replication with ticket exchange",
        syntax: "lg p2p <SUBCOMMAND> [ARGS]",
        description: "Generates self-contained lg-ticket:// tokens and synchronizes databases directly across the Internet without static IP configuration.",
        flags: &[
            ("ticket <DATA_DIR>", "Generate a portable WAN ticket for this node (--endpoint, --token)"),
            ("sync <DATA_DIR> <TICKET>", "Replicate from the peer named in a ticket"),
        ],
        examples: &[
            "lg p2p ticket ./my-storage --endpoint 198.51.100.2:7700 --token <REPLICATION_TOKEN>",
            "lg p2p sync ./replica-storage lg-ticket://...",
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
            ("create <ENDPOINT>", "Mint a new Magic Drop link (defaults to 24h expiration)"),
            ("--label <NAME>", "Human-readable album title (e.g. 'Vacation Photos')"),
            ("--prefix <DIR>", "Target destination folder inside vault (default: 'drops/')"),
            ("--expires-hours <N>", "Expiration time in hours (default: 24)"),
            ("--max-gb <GB>", "Optional upload quota limit in gigabytes"),
            ("list <ENDPOINT>", "List all active Magic Drop links"),
        ],
        examples: &[
            "lg drop create http://127.0.0.1:7700 --label \"Wedding Photos\" --prefix \"drops/wedding/\" --expires-hours 48 --token <ADMIN_TOKEN>",
            "lg drop list http://127.0.0.1:7700 --token <ADMIN_TOKEN>",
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

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        App::new("http://127.0.0.1:7700".to_string(), None, HttpClient::new()).unwrap()
    }

    /// A listing endpoint over the names `a`..`e` that honours `after` and
    /// `limit`, like the daemon's keyset pagination.
    async fn spawn_listing_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const NAMES: [&str; 5] = ["a", "b", "c", "d", "e"];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = vec![0u8; 4096];
                let read = socket.read(&mut request).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&request[..read]).to_string();
                let target = head.split_whitespace().nth(1).unwrap_or("").to_string();
                let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
                let param = |key: &str| {
                    query
                        .split('&')
                        .find_map(|pair| pair.strip_prefix(&format!("{key}=")))
                        .map(str::to_string)
                };
                let after = param("after");
                let limit: usize = param("limit").and_then(|v| v.parse().ok()).unwrap_or(1000);
                let start = after
                    .as_deref()
                    .and_then(|after| NAMES.iter().position(|name| *name == after))
                    .map(|index| index + 1)
                    .unwrap_or(0);
                let page: Vec<&str> = NAMES.iter().skip(start).take(limit).copied().collect();
                let next = (start + page.len() < NAMES.len())
                    .then(|| page.last().copied())
                    .flatten();
                let objects: Vec<serde_json::Value> = page
                    .iter()
                    .map(|name| {
                        serde_json::json!({
                            "name": name, "size": 1, "version": 1, "content_hash": "00"
                        })
                    })
                    .collect();
                let body = serde_json::json!({
                    "names": page, "objects": objects, "next_after": next
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn explorer_listing_follows_cursor_and_flags_truncation() {
        let endpoint = spawn_listing_server().await;
        let client = Client::new(&endpoint).unwrap();

        let (all, truncated) = list_explorer_objects(&client, 2, 100).await.unwrap();
        let names: Vec<&str> = all.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b", "c", "d", "e"]);
        assert!(!truncated);
        assert!(all.iter().all(|item| item.meta.is_some()));

        let (capped, truncated) = list_explorer_objects(&client, 2, 3).await.unwrap();
        let names: Vec<&str> = capped.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b", "c"]);
        assert!(truncated);
    }

    #[test]
    fn cached_object_filter_rebuilds_and_clamps_selection() {
        let mut app = app();
        app.objects = vec![
            ObjectItem {
                name: "docs/Readme.md".into(),
                meta: None,
            },
            ObjectItem {
                name: "photos/cat.jpg".into(),
                meta: None,
            },
        ];
        app.selected_index = 9;
        app.search_filter = "README".into();
        app.rebuild_visible_indices();
        assert_eq!(app.visible_object_indices(), &[0]);
        assert_eq!(app.selected_index, 0);

        app.search_filter.clear();
        app.rebuild_visible_indices();
        assert_eq!(app.visible_object_indices(), &[0, 1]);
    }

    #[test]
    fn metrics_parser_reads_labelled_samples_and_ignores_comments_and_floats() {
        let mut app = app();
        app.parse_metrics(
            "# HELP lg_requests_total requests\n# TYPE lg_requests_total counter\nlg_requests_total{node=\"7f3a\"} 42\nlg_active_sessions 7\nlg_bytes_in_total 1.5\n",
        );
        let metrics = app.metrics.unwrap();
        assert_eq!(metrics.requests_total, 42);
        assert_eq!(metrics.active_sessions, 7);
        assert_eq!(metrics.bytes_in_total, 0);
    }

    #[test]
    fn admin_result_is_operator_friendly() {
        let message = summarize_admin_result(
            AdminOperation::Scrub,
            r#"{"blobs_checked":4,"packed_blobs_checked":2,"corrupt":["a"],"packed_corrupt":[],"strays":[]}"#,
        );
        assert!(message.contains("4 loose + 2 packed"));
        assert!(message.contains("corrupt loose=1"));
    }
}
