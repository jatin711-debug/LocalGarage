//! Optional HTTP embedder client and derived multimodal semantic search.
//!
//! All embeddings and zero-shot category tags live solely in the derived
//! SQLite index (`object_embeddings`, `object_tags`) and are never journaled or
//! replicated. Deleting `index.db` loses zero authoritative state and triggers
//! asynchronous re-indexing when an embedder endpoint is configured.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use image::imageops::FilterType;
use lg_core::hash::Blake3;
use lg_core::index::ObjectVersion;
use parking_lot::Mutex as SyncMutex;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, Notify};

use crate::AppState;

/// Default model name matching Ollama's `google/embeddinggemma-2` package.
pub const DEFAULT_EMBEDDER_MODEL: &str = "embeddinggemma-2:440m-bf16-text-vision";
/// Default Matryoshka truncated dimension (3x smaller than 768d, ~95%+ quality).
pub const DEFAULT_EMBEDDER_DIM: u32 = 256;
/// Maximum verified image payload read into memory for embedding resize.
const MAX_IMAGE_EMBED_BYTES: u64 = 20 * 1024 * 1024;
/// Maximum verified text prefix read for text/code embedding.
const MAX_TEXT_EMBED_BYTES: u64 = 16 * 1024;
/// Maximum UTF-8 characters sent to the embedder per text object.
const MAX_TEXT_EMBED_CHARS: usize = 4_000;
/// Maximum image dimension (longest edge) sent to the multimodal embedder.
/// 640px preserves document OCR legibility while keeping payloads small.
const EMBED_IMAGE_MAX_EDGE: u32 = 640;
/// Minimum cosine similarity for assigning a zero-shot smart filter tag.
const SMART_TAG_THRESHOLD: f32 = 0.24;
/// Maximum zero-shot tags stored per object.
const MAX_TAGS_PER_OBJECT: usize = 2;

/// Zero-shot category anchors used to compute smart filter chips at index time.
pub const SMART_TAG_ANCHORS: &[(&str, &str)] = &[
    (
        "documents",
        "scanned paper document, form, contract, letter, report, PDF page with printed text",
    ),
    (
        "receipts",
        "store receipt, itemized bill, purchase invoice, payment slip, tax receipt",
    ),
    (
        "pets",
        "pet animal, dog, puppy, cat, kitten, bird, domestic animal",
    ),
    (
        "people",
        "portrait photo of a person, human face, group of people, selfie, family",
    ),
    (
        "screenshots",
        "computer or smartphone screenshot, user interface, app window, chat screen",
    ),
    (
        "nature",
        "nature landscape, mountains, forest, beach, ocean, sunset, flowers, outdoors",
    ),
    (
        "food",
        "food dish, meal on plate, restaurant cuisine, dessert, coffee, cooking",
    ),
    (
        "vehicles",
        "car, motorcycle, bicycle, truck, train, airplane, boat, vehicle",
    ),
    (
        "code",
        "source code, programming script, terminal console, configuration file, software",
    ),
];

/// Configuration for the optional external HTTP embedder sidecar.
#[derive(Debug, Clone)]
pub struct EmbedderConfig {
    /// Base URL or full endpoint URL (e.g. `http://127.0.0.1:11434`,
    /// `http://127.0.0.1:11434/api/embed`, or `http://127.0.0.1:8080/v1/embeddings`).
    pub url: String,
    /// Model identifier forwarded to the embedder API.
    pub model: String,
    /// Target Matryoshka output dimension (`128`, `256`, `512`, or `768`).
    pub dim: u32,
    /// Optional bearer API key for authenticated embedding servers.
    pub api_key: Option<String>,
    /// Explicit opt-in to persist plaintext-derived embeddings on encrypted vaults.
    pub allow_encrypted: bool,
    /// Per-request HTTP timeout.
    pub timeout: Duration,
}

impl EmbedderConfig {
    pub fn new(url: String) -> Self {
        Self {
            url,
            model: DEFAULT_EMBEDDER_MODEL.to_string(),
            dim: DEFAULT_EMBEDDER_DIM,
            api_key: None,
            allow_encrypted: false,
            timeout: Duration::from_secs(30),
        }
    }

    /// Normalize the requested dimension to a supported Matryoshka tier.
    pub fn normalized_dim(&self) -> u32 {
        match self.dim {
            128 | 256 | 512 | 768 => self.dim,
            d if d < 192 => 128,
            d if d < 384 => 256,
            d if d < 640 => 512,
            _ => 768,
        }
    }

    fn protocol(&self) -> EmbedderProtocol {
        let trimmed = self.url.trim().trim_end_matches('/');
        if trimmed.ends_with("/v1/embeddings") || trimmed.ends_with("/embeddings") {
            EmbedderProtocol::OpenAi {
                endpoint: trimmed.to_string(),
            }
        } else if trimmed.ends_with("/api/embed") || trimmed.ends_with("/api/embeddings") {
            EmbedderProtocol::Ollama {
                endpoint: trimmed.to_string(),
            }
        } else {
            EmbedderProtocol::Ollama {
                endpoint: format!("{trimmed}/api/embed"),
            }
        }
    }
}

#[derive(Debug, Clone)]
enum EmbedderProtocol {
    Ollama { endpoint: String },
    OpenAi { endpoint: String },
}

/// Public JSON status snapshot returned by `GET /v1/search/status`.
#[derive(Debug, Clone, Serialize)]
pub struct SearchStatus {
    pub enabled: bool,
    pub active: bool,
    pub encrypted_blocked: bool,
    pub model: Option<String>,
    pub dim: Option<u32>,
    pub indexed_count: u64,
    pub total_count: u64,
    pub pending_count: u64,
    pub indexing: bool,
    pub available_tags: Vec<String>,
    pub smart_tags: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

type TagAnchors = Vec<(&'static str, Vec<f32>)>;

/// Runtime coordinator for optional semantic search and background indexing.
pub struct SearchService {
    config: Option<EmbedderConfig>,
    encrypted_blocked: bool,
    client: Option<reqwest::Client>,
    anchors: AsyncMutex<Option<TagAnchors>>,
    notify: Arc<Notify>,
    indexing: AtomicBool,
    last_error: SyncMutex<Option<String>>,
}

impl SearchService {
    pub fn new(config: Option<EmbedderConfig>, vault_encrypted: bool) -> Self {
        let encrypted_blocked = config
            .as_ref()
            .is_some_and(|cfg| vault_encrypted && !cfg.allow_encrypted);
        let client = config.as_ref().and_then(|cfg| {
            if encrypted_blocked {
                return None;
            }
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .timeout(cfg.timeout)
                .tcp_nodelay(true)
                .build()
                .ok()
        });
        Self {
            config,
            encrypted_blocked,
            client,
            anchors: AsyncMutex::new(None),
            notify: Arc::new(Notify::new()),
            indexing: AtomicBool::new(false),
            last_error: SyncMutex::new(None),
        }
    }

    pub fn is_active(&self) -> bool {
        self.config.is_some() && !self.encrypted_blocked && self.client.is_some()
    }

    pub fn is_configured(&self) -> bool {
        self.config.is_some()
    }

    pub fn encrypted_blocked(&self) -> bool {
        self.encrypted_blocked
    }

    pub fn model(&self) -> Option<&str> {
        self.config.as_ref().map(|c| c.model.as_str())
    }

    pub fn dim(&self) -> Option<u32> {
        self.config.as_ref().map(EmbedderConfig::normalized_dim)
    }

    /// Wake the background indexer after an object commit or admin reindex request.
    pub fn notify_work(&self) {
        if self.is_active() {
            self.notify.notify_one();
        }
    }

    pub fn notifier(&self) -> Arc<Notify> {
        self.notify.clone()
    }

    fn set_error(&self, err: Option<String>) {
        *self.last_error.lock() = err;
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().clone()
    }

    pub fn is_indexing(&self) -> bool {
        self.indexing.load(Ordering::Relaxed)
    }

    /// Build a live status snapshot from the derived SQLite index.
    pub fn status(&self, reader: &lg_core::EngineReader) -> SearchStatus {
        let smart_tags: Vec<&'static str> = SMART_TAG_ANCHORS.iter().map(|(k, _)| *k).collect();
        let Some(cfg) = &self.config else {
            return SearchStatus {
                enabled: false,
                active: false,
                encrypted_blocked: false,
                model: None,
                dim: None,
                indexed_count: 0,
                total_count: 0,
                pending_count: 0,
                indexing: false,
                available_tags: Vec::new(),
                smart_tags,
                last_error: None,
            };
        };
        let dim = cfg.normalized_dim();
        let (indexed_count, total_count, available_tags) = if self.is_active() {
            reader
                .embedding_stats(&cfg.model, dim)
                .unwrap_or((0, 0, Vec::new()))
        } else {
            (0, 0, Vec::new())
        };
        SearchStatus {
            enabled: true,
            active: self.is_active(),
            encrypted_blocked: self.encrypted_blocked,
            model: Some(cfg.model.clone()),
            dim: Some(dim),
            indexed_count,
            total_count,
            pending_count: total_count.saturating_sub(indexed_count),
            indexing: self.is_indexing(),
            available_tags,
            smart_tags,
            last_error: self.last_error(),
        }
    }

    /// Embed a natural-language search query using EmbeddingGemma-2's query prompt format.
    pub async fn embed_query(&self, query: &str) -> Result<Vec<f32>, String> {
        let prompt = format!("task: search result | query: {}", query.trim());
        self.embed_text_raw(&prompt).await
    }

    /// Embed a text document snippet using EmbeddingGemma-2's document prompt format.
    pub async fn embed_document_text(&self, title: &str, text: &str) -> Result<Vec<f32>, String> {
        let prompt = format!("title: {title} | text: {text}");
        self.embed_text_raw(&prompt).await
    }

    /// Embed an image (already resized & JPEG/PNG encoded) with no text prefix.
    pub async fn embed_image_bytes(
        &self,
        image_bytes: &[u8],
        mime: &str,
    ) -> Result<Vec<f32>, String> {
        let cfg = self
            .config
            .as_ref()
            .ok_or_else(|| "embedder is not configured".to_string())?;
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| "embedder client unavailable".to_string())?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(image_bytes);
        let raw = match cfg.protocol() {
            EmbedderProtocol::Ollama { endpoint } => {
                let payload = serde_json::json!({
                    "model": cfg.model,
                    "input": "",
                    "images": [b64],
                });
                self.post_embed(client, &endpoint, cfg.api_key.as_deref(), &payload)
                    .await?
            }
            EmbedderProtocol::OpenAi { endpoint } => {
                let data_uri = format!("data:{mime};base64,{b64}");
                let payload = serde_json::json!({
                    "model": cfg.model,
                    "input": [data_uri],
                });
                self.post_embed(client, &endpoint, cfg.api_key.as_deref(), &payload)
                    .await?
            }
        };
        normalize_matryoshka(raw, cfg.normalized_dim())
    }

    async fn embed_text_raw(&self, input: &str) -> Result<Vec<f32>, String> {
        let cfg = self
            .config
            .as_ref()
            .ok_or_else(|| "embedder is not configured".to_string())?;
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| "embedder client unavailable".to_string())?;
        let raw = match cfg.protocol() {
            EmbedderProtocol::Ollama { endpoint } => {
                let payload = serde_json::json!({
                    "model": cfg.model,
                    "input": input,
                });
                self.post_embed(client, &endpoint, cfg.api_key.as_deref(), &payload)
                    .await?
            }
            EmbedderProtocol::OpenAi { endpoint } => {
                let payload = serde_json::json!({
                    "model": cfg.model,
                    "input": input,
                });
                self.post_embed(client, &endpoint, cfg.api_key.as_deref(), &payload)
                    .await?
            }
        };
        normalize_matryoshka(raw, cfg.normalized_dim())
    }

    async fn post_embed(
        &self,
        client: &reqwest::Client,
        endpoint: &str,
        api_key: Option<&str>,
        payload: &serde_json::Value,
    ) -> Result<Vec<f32>, String> {
        let mut req = client.post(endpoint).json(payload);
        if let Some(key) = api_key {
            req = req.bearer_auth(key);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("embedder request failed: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(format!(
                "embedder HTTP {status}: {}",
                body.chars().take(200).collect::<String>()
            ));
        }
        let body: EmbedResponse = resp
            .json()
            .await
            .map_err(|e| format!("invalid embedder JSON response: {e}"))?;
        body.into_vector()
            .ok_or_else(|| "embedder response contained no embedding vector".to_string())
    }

    /// Lazily compute and cache anchor embeddings for zero-shot smart tags.
    async fn anchor_vectors(&self) -> Result<Vec<(&'static str, Vec<f32>)>, String> {
        let mut guard = self.anchors.lock().await;
        if let Some(cached) = guard.as_ref() {
            return Ok(cached.clone());
        }
        let mut built = Vec::with_capacity(SMART_TAG_ANCHORS.len());
        for &(tag, prompt) in SMART_TAG_ANCHORS {
            let vec = self.embed_query(prompt).await?;
            built.push((tag, vec));
        }
        *guard = Some(built.clone());
        Ok(built)
    }

    /// Compute zero-shot smart tags for an L2-normalized object vector.
    async fn classify_tags(&self, object_vec: &[f32]) -> Vec<(&'static str, f32)> {
        let Ok(anchors) = self.anchor_vectors().await else {
            return Vec::new();
        };
        let mut scored: Vec<(&'static str, f32)> = anchors
            .iter()
            .map(|(tag, anchor)| (*tag, dot_product(object_vec, anchor)))
            .filter(|(_, score)| *score >= SMART_TAG_THRESHOLD)
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        scored.truncate(MAX_TAGS_PER_OBJECT);
        scored
    }

    /// Index up to `batch_limit` unindexed live objects. Returns the count indexed.
    pub async fn index_pending_batch(
        &self,
        state: &AppState,
        batch_limit: usize,
    ) -> Result<usize, String> {
        let Some(cfg) = self.config.clone() else {
            return Ok(0);
        };
        if !self.is_active() {
            return Ok(0);
        }
        if self
            .indexing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(0);
        }
        struct ResetFlag<'a>(&'a AtomicBool);
        impl Drop for ResetFlag<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = ResetFlag(&self.indexing);

        let dim = cfg.normalized_dim();
        let model = cfg.model.clone();
        let reader = state.reader();
        let candidates = tokio::task::spawn_blocking(move || {
            reader.unindexed_live_objects(&model, dim, batch_limit)
        })
        .await
        .map_err(|e| format!("index reader join failed: {e}"))?
        .map_err(|e| format!("failed to list unindexed objects: {e}"))?;

        if candidates.is_empty() {
            self.set_error(None);
            return Ok(0);
        }

        let mut indexed = 0usize;
        for object in candidates {
            match self.embed_object(state, &object).await {
                Ok(vec) => {
                    let tags = self.classify_tags(&vec).await;
                    let hash = object.content_hash;
                    let model = cfg.model.clone();
                    let owned_tags: Vec<(&'static str, f32)> = tags;
                    let engine_arc = state.engine().clone();
                    let write_res = tokio::task::spawn_blocking(move || {
                        let mut engine = engine_arc.lock();
                        engine.put_object_embedding(hash, &model, dim, &vec, &owned_tags)
                    })
                    .await
                    .map_err(|e| format!("embedding write task failed: {e}"))?;
                    if let Err(e) = write_res {
                        let msg = format!("failed to persist embedding: {e}");
                        self.set_error(Some(msg.clone()));
                        return Err(msg);
                    }
                    indexed += 1;
                }
                Err(err) => {
                    tracing::debug!(object = %object.name, error = %err, "semantic embed failed");
                    self.set_error(Some(err.clone()));
                    // Stop this batch on transport/server error so we don't hammer an offline server.
                    return Err(err);
                }
            }
        }
        self.set_error(None);
        Ok(indexed)
    }

    async fn embed_object(
        &self,
        state: &AppState,
        object: &ObjectVersion,
    ) -> Result<Vec<f32>, String> {
        let display_name = strip_user_prefix(&object.name);
        if is_embeddable_image(display_name) && object.size <= MAX_IMAGE_EMBED_BYTES {
            if let Some(bytes) = read_verified_prefix(state, object, MAX_IMAGE_EMBED_BYTES).await? {
                if let Some(resized) = resize_image_for_embedding(bytes).await {
                    return self.embed_image_bytes(&resized, "image/jpeg").await;
                }
            }
        }

        if is_embeddable_text(display_name) {
            if let Some(bytes) = read_verified_prefix(state, object, MAX_TEXT_EMBED_BYTES).await? {
                let snippet: String = String::from_utf8_lossy(&bytes)
                    .chars()
                    .take(MAX_TEXT_EMBED_CHARS)
                    .collect();
                let trimmed = snippet.trim();
                if !trimmed.is_empty() {
                    return self.embed_document_text(display_name, trimmed).await;
                }
            }
        }

        // Metadata/filename fallback for binaries, large videos, or empty files.
        let summary = display_name.replace(['/', '_', '-', '.'], " ");
        self.embed_document_text(display_name, &summary).await
    }
}

/// Deserialize either Ollama `/api/embed`, legacy Ollama `/api/embeddings`,
/// or OpenAI `/v1/embeddings` responses.
#[derive(Debug, Deserialize)]
struct EmbedResponse {
    embeddings: Option<Vec<Vec<f32>>>,
    embedding: Option<Vec<f32>>,
    data: Option<Vec<OpenAiEmbeddingItem>>,
}

#[derive(Debug, Deserialize)]
struct OpenAiEmbeddingItem {
    embedding: Vec<f32>,
}

impl EmbedResponse {
    fn into_vector(self) -> Option<Vec<f32>> {
        if let Some(mut list) = self.embeddings {
            if !list.is_empty() {
                return Some(list.swap_remove(0));
            }
        }
        if let Some(vec) = self.embedding {
            return Some(vec);
        }
        if let Some(mut data) = self.data {
            if !data.is_empty() {
                return Some(data.swap_remove(0).embedding);
            }
        }
        None
    }
}

/// Truncate to Matryoshka dimension `dim` and L2 re-normalize, rejecting non-finite values.
pub fn normalize_matryoshka(mut raw: Vec<f32>, dim: u32) -> Result<Vec<f32>, String> {
    let target = dim as usize;
    if raw.len() < target {
        return Err(format!(
            "embedder returned {} dimensions, fewer than configured dim {target}",
            raw.len()
        ));
    }
    raw.truncate(target);
    let mut sum_sq = 0.0f64;
    for &v in &raw {
        if !v.is_finite() {
            return Err(
                "embedder returned non-finite vector component (check fp16 overflow)".into(),
            );
        }
        sum_sq += f64::from(v) * f64::from(v);
    }
    let norm = sum_sq.sqrt();
    if !norm.is_finite() || norm <= 1e-12 {
        return Err("embedder returned zero-norm vector".into());
    }
    let inv = (1.0 / norm) as f32;
    for v in &mut raw {
        *v *= inv;
    }
    Ok(raw)
}

/// SIMD-friendly 4-way unrolled dot product for L2-normalized embedding vectors.
#[inline]
pub fn dot_product(a: &[f32], b: &[f32]) -> f32 {
    let len = a.len().min(b.len());
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let chunks = len / 4;
    let mut i = 0usize;
    for _ in 0..chunks {
        s0 += a[i] * b[i];
        s1 += a[i + 1] * b[i + 1];
        s2 += a[i + 2] * b[i + 2];
        s3 += a[i + 3] * b[i + 3];
        i += 4;
    }
    let mut sum = (s0 + s1) + (s2 + s3);
    while i < len {
        sum += a[i] * b[i];
        i += 1;
    }
    sum
}

/// Read up to `max_bytes` of verified plaintext bytes for an object version.
async fn read_verified_prefix(
    state: &AppState,
    object: &ObjectVersion,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, String> {
    if object.size == 0 {
        return Ok(Some(Vec::new()));
    }
    let reader = state.reader();
    let name = object.name.clone();
    let expected_hash = object.content_hash;
    let end = object.size.min(max_bytes).saturating_sub(1);
    tokio::task::spawn_blocking(move || -> Result<Option<Vec<u8>>, String> {
        let Some(plan) = reader
            .read_plan(&name)
            .map_err(|e| format!("failed to build read plan: {e}"))?
        else {
            return Ok(None);
        };
        if plan.head.content_hash != expected_hash {
            return Ok(None);
        }
        let blob_reader = reader.blob_reader();
        let mut out = Vec::with_capacity((end as usize).saturating_add(1).min(64 * 1024));
        blob_reader
            .stream_range(&plan, 0, end, &mut out)
            .map_err(|e| format!("verified prefix read failed: {e}"))?;
        Ok(Some(out))
    })
    .await
    .map_err(|e| format!("verified read join failed: {e}"))?
}

async fn resize_image_for_embedding(bytes: Vec<u8>) -> Option<Vec<u8>> {
    tokio::task::spawn_blocking(move || {
        let img = image::load_from_memory(&bytes).ok()?;
        let resized = if img.width() > EMBED_IMAGE_MAX_EDGE || img.height() > EMBED_IMAGE_MAX_EDGE {
            img.resize(
                EMBED_IMAGE_MAX_EDGE,
                EMBED_IMAGE_MAX_EDGE,
                FilterType::Triangle,
            )
        } else {
            img
        };
        let rgb = resized.to_rgb8();
        let mut out = Cursor::new(Vec::with_capacity(32 * 1024));
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
        enc.encode_image(&rgb).ok()?;
        Some(out.into_inner())
    })
    .await
    .ok()
    .flatten()
}

fn strip_user_prefix(internal_name: &str) -> &str {
    if let Some(rest) = internal_name.strip_prefix("users/") {
        if let Some((_, tail)) = rest.split_once('/') {
            return tail;
        }
    }
    internal_name
}

fn is_embeddable_image(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    ext.eq_ignore_ascii_case("jpg")
        || ext.eq_ignore_ascii_case("jpeg")
        || ext.eq_ignore_ascii_case("png")
        || ext.eq_ignore_ascii_case("webp")
}

fn is_embeddable_text(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "txt"
            | "md"
            | "markdown"
            | "json"
            | "toml"
            | "yaml"
            | "yml"
            | "csv"
            | "tsv"
            | "log"
            | "rs"
            | "py"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "go"
            | "c"
            | "cc"
            | "cpp"
            | "h"
            | "hpp"
            | "java"
            | "kt"
            | "swift"
            | "rb"
            | "sh"
            | "bash"
            | "sql"
            | "html"
            | "htm"
            | "css"
            | "xml"
            | "ini"
            | "cfg"
            | "conf"
            | "env"
    )
}

/// Query parameters for [`rank_candidates`].
pub struct RankQuery<'a> {
    pub query_vec: Option<&'a [f32]>,
    pub lexical_query_lower: Option<&'a str>,
    pub mode: SearchMode,
    pub tag_filter: Option<&'a str>,
    pub min_score: f32,
}

/// Score owner-scoped candidate objects against an embedded query vector and
/// fuse with lexical filename hits.
pub fn rank_candidates(
    details: Vec<ObjectVersion>,
    embeddings: &HashMap<Blake3, Vec<f32>>,
    tags_map: &HashMap<Blake3, Vec<String>>,
    query: &RankQuery<'_>,
) -> Vec<RankedObject> {
    let mut ranked = Vec::with_capacity(details.len());
    for detail in details {
        let obj_tags = tags_map.get(&detail.content_hash).cloned();
        if let Some(wanted_tag) = query.tag_filter {
            let has_tag = obj_tags
                .as_ref()
                .is_some_and(|list| list.iter().any(|t| t.eq_ignore_ascii_case(wanted_tag)));
            if !has_tag {
                continue;
            }
        }

        let lexical_match = query
            .lexical_query_lower
            .map(|needle| contains_ignore_ascii_case(strip_user_prefix(&detail.name), needle))
            .unwrap_or(true);

        let semantic_score = query.query_vec.and_then(|q| {
            embeddings
                .get(&detail.content_hash)
                .map(|v| dot_product(q, v))
        });

        let keep_score = match (query.mode, query.lexical_query_lower) {
            (_, None) => Some(None),
            (SearchMode::Lexical, Some(_)) => lexical_match.then_some(None),
            (SearchMode::Semantic, Some(_)) => {
                semantic_score.filter(|&s| s >= query.min_score).map(Some)
            }
            (SearchMode::Hybrid, Some(_)) => {
                let sem_hit = semantic_score.filter(|&s| s >= query.min_score);
                if let Some(s) = sem_hit {
                    // Mild boost when both semantic meaning and filename match.
                    let fused = if lexical_match {
                        (s + 0.12).min(1.0)
                    } else {
                        s
                    };
                    Some(Some(fused))
                } else if lexical_match {
                    Some(Some(semantic_score.unwrap_or(query.min_score)))
                } else {
                    None
                }
            }
        };

        if let Some(score) = keep_score {
            ranked.push(RankedObject {
                version: detail,
                score,
                tags: obj_tags.filter(|t| !t.is_empty()),
            });
        }
    }

    if matches!(query.mode, SearchMode::Semantic | SearchMode::Hybrid)
        && query.lexical_query_lower.is_some()
    {
        ranked.sort_by(|a, b| {
            let sa = a.score.unwrap_or(f32::NEG_INFINITY);
            let sb = b.score.unwrap_or(f32::NEG_INFINITY);
            sb.total_cmp(&sa)
                .then_with(|| a.version.name.cmp(&b.version.name))
        });
    }

    ranked
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Hybrid,
    Semantic,
    Lexical,
}

impl SearchMode {
    pub fn parse(raw: Option<&str>, embedder_active: bool) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("lexical") => Self::Lexical,
            Some("semantic") => Self::Semantic,
            Some("hybrid") => Self::Hybrid,
            _ => {
                if embedder_active {
                    Self::Hybrid
                } else {
                    Self::Lexical
                }
            }
        }
    }
}

pub struct RankedObject {
    pub version: ObjectVersion,
    pub score: Option<f32>,
    pub tags: Option<Vec<String>>,
}

fn contains_ignore_ascii_case(haystack: &str, needle_lower: &str) -> bool {
    let needle = needle_lower.as_bytes();
    if needle.is_empty() {
        return true;
    }
    let hay = haystack.as_bytes();
    if needle.len() > hay.len() {
        return false;
    }
    if needle_lower.is_ascii() {
        hay.windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
    } else {
        haystack.to_lowercase().contains(needle_lower)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matryoshka_truncates_and_l2_normalizes() {
        let mut raw = vec![0.0f32; 768];
        raw[0] = 3.0;
        raw[1] = 4.0;
        let out = normalize_matryoshka(raw, 256).unwrap();
        assert_eq!(out.len(), 256);
        assert!((out[0] - 0.6).abs() < 1e-6);
        assert!((out[1] - 0.8).abs() < 1e-6);
        assert!((dot_product(&out, &out) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn matryoshka_rejects_non_finite_and_zero_vectors() {
        let mut bad = vec![0.0f32; 256];
        bad[10] = f32::NAN;
        assert!(normalize_matryoshka(bad, 256).is_err());
        assert!(normalize_matryoshka(vec![0.0; 256], 256).is_err());
        assert!(normalize_matryoshka(vec![1.0; 64], 256).is_err());
    }
}
