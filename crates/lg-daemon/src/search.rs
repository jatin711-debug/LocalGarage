//! Optional HTTP embedder client and derived multimodal semantic search.
//!
//! All embeddings and zero-shot category tags live solely in the derived
//! SQLite index (`object_embeddings`, `object_tags`) and are never journaled or
//! replicated. Deleting `index.db` loses zero authoritative state and triggers
//! asynchronous re-indexing when an embedder endpoint is configured.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use image::imageops::FilterType;
use image::ImageDecoder as _;
use lg_core::hash::Blake3;
use lg_core::index::ObjectVersion;
use parking_lot::Mutex as SyncMutex;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, Notify};

use crate::retry::{FailedLast, Progress};
use crate::AppState;

/// Default model name matching Ollama's `google/embeddinggemma-2` package.
pub const DEFAULT_EMBEDDER_MODEL: &str = "embeddinggemma-2:440m-bf16-text-vision";
/// Default Matryoshka truncated dimension (3x smaller than 768d, ~95%+ quality).
pub const DEFAULT_EMBEDDER_DIM: u32 = 256;
/// Maximum verified image payload read into memory for embedding resize.
pub(crate) const MAX_IMAGE_EMBED_BYTES: u64 = 20 * 1024 * 1024;
/// Maximum verified text prefix read for text/code embedding.
const MAX_TEXT_EMBED_BYTES: u64 = 16 * 1024;
/// Maximum UTF-8 characters sent to the embedder per text object.
const MAX_TEXT_EMBED_CHARS: usize = 4_000;
/// Maximum image dimension (longest edge) sent to the multimodal embedder.
/// 640px preserves document OCR legibility while keeping payloads small.
const EMBED_IMAGE_MAX_EDGE: u32 = 640;
/// Score added when a filename match backs up the semantic score.
const LEXICAL_BOOST: f32 = 0.12;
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

/// Score cutoffs for one embedding model and dimension.
///
/// Cosine scores are not comparable between models, so cutoffs must not be
/// either. EmbeddingGemma-2 scores unrelated query/object pairs around 0.58 at
/// 256 dimensions, where many other models score them near zero.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ScoreProfile {
    /// Default `min_score` for semantic hits when the request sets none.
    min_score: f32,
    tag_rule: TagRule,
}

/// How a zero-shot smart tag earns its place on an object.
#[derive(Debug, Clone, Copy, PartialEq)]
enum TagRule {
    /// The anchor score itself must reach this value.
    Absolute(f32),
    /// The anchor score must beat the object's mean over all anchors by this
    /// much, which cancels a model's high baseline similarity.
    AboveMean(f32),
}

impl ScoreProfile {
    /// Uncalibrated models keep permissive cutoffs, because a value tuned for
    /// a different model could hide every result.
    fn for_model(model: &str, dim: u32) -> Self {
        if !model.to_ascii_lowercase().contains("embeddinggemma-2") {
            return Self {
                min_score: 0.22,
                tag_rule: TagRule::Absolute(0.24),
            };
        }
        // Measured on 54 mixed photo/text/code objects with 66 matching and 44
        // non-matching queries: the highest cutoff, in 0.01 steps, at which no
        // matching query came back empty. Fewer dimensions raise the baseline.
        let min_score = match dim {
            128 => 0.77,
            256 => 0.67,
            _ => 0.65,
        };
        Self {
            min_score,
            tag_rule: TagRule::AboveMean(0.07),
        }
    }
}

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

/// What the indexer could derive from one object's content.
enum ObjectEmbedding {
    Vector(Vec<f32>),
    /// Nothing the embedder can read: unsupported type, undecodable or
    /// oversized image, or empty file.
    NoContent,
    /// The name was deleted or overwritten after it was listed.
    Changed,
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
    failed: FailedLast,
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
            failed: FailedLast::default(),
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

    fn score_profile(&self) -> ScoreProfile {
        ScoreProfile::for_model(
            self.model().unwrap_or_default(),
            self.dim().unwrap_or(DEFAULT_EMBEDDER_DIM),
        )
    }

    /// Default minimum semantic score for the configured model and dimension.
    pub fn default_min_score(&self) -> f32 {
        self.score_profile().min_score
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
    ///
    /// With an `owner` prefix the counts and tags cover only that account, and
    /// the last error is left out, because it can quote someone else's file.
    /// `None` covers the whole node.
    pub fn status(&self, reader: &lg_core::EngineReader, owner: Option<&str>) -> SearchStatus {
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
                .embedding_stats(owner.unwrap_or_default(), &cfg.model, dim)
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
            last_error: self.last_error().filter(|_| owner.is_none()),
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
        let scored = anchors
            .iter()
            .map(|(tag, anchor)| (*tag, dot_product(object_vec, anchor)))
            .collect();
        select_tags(scored, self.score_profile().tag_rule)
    }

    /// Index up to `batch_limit` unindexed live objects, starting no new one
    /// after `time`.
    ///
    /// Stops at the first error, so an offline embedder is not hammered. That
    /// object stays pending and is retried after the rest.
    pub async fn index_pending_batch(
        &self,
        state: &AppState,
        batch_limit: usize,
        time: Option<Duration>,
    ) -> Result<Progress, String> {
        let Some(cfg) = self.config.clone() else {
            return Ok(Progress::default());
        };
        if !self.is_active() {
            return Ok(Progress::default());
        }
        if self
            .indexing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(Progress::default());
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
        let window = self.failed.window(batch_limit);
        let candidates =
            tokio::task::spawn_blocking(move || reader.unindexed_live_objects(&model, dim, window))
                .await
                .map_err(|e| format!("index reader join failed: {e}"))?
                .map_err(|e| format!("failed to list unindexed objects: {e}"))?;

        let batch = self.failed.next_batch(candidates, window, batch_limit);
        let mut progress = Progress {
            done: 0,
            more: batch.len() == batch_limit,
        };
        let started = Instant::now();
        for object in batch {
            if time.is_some_and(|time| started.elapsed() >= time) {
                progress.more = true;
                break;
            }
            match self.embed_object(state, &object).await {
                Ok(ObjectEmbedding::Changed) => {}
                Ok(outcome) => {
                    // An empty vector records "processed, nothing to embed".
                    // Readers skip it because its length does not match `dim`,
                    // and it keeps the object from being retried forever.
                    let (vec, tags) = match outcome {
                        ObjectEmbedding::Vector(vec) => {
                            let tags = self.classify_tags(&vec).await;
                            (vec, tags)
                        }
                        _ => (Vec::new(), Vec::new()),
                    };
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
                    self.failed.record_success(hash);
                    progress.done += 1;
                }
                Err(err) => {
                    tracing::debug!(object = %object.name, error = %err, "semantic embed failed");
                    self.set_error(Some(err.clone()));
                    self.failed.record_failure(object.content_hash);
                    return Err(err);
                }
            }
        }
        self.set_error(None);
        Ok(progress)
    }

    /// Embed an object's content. A filename alone is never embedded: such
    /// short, vague text scores close to almost any query. Hybrid search still
    /// finds those objects by filename.
    async fn embed_object(
        &self,
        state: &AppState,
        object: &ObjectVersion,
    ) -> Result<ObjectEmbedding, String> {
        let display_name = strip_user_prefix(&object.name);
        if is_embeddable_image(display_name) && object.size <= MAX_IMAGE_EMBED_BYTES {
            let Some(bytes) = read_verified_prefix(state, object, MAX_IMAGE_EMBED_BYTES).await?
            else {
                return Ok(ObjectEmbedding::Changed);
            };
            if let Some(resized) = upright_jpeg(bytes, EMBED_IMAGE_MAX_EDGE).await {
                let vec = self.embed_image_bytes(&resized, "image/jpeg").await?;
                return Ok(ObjectEmbedding::Vector(vec));
            }
        }

        if is_embeddable_text(display_name) {
            let Some(bytes) = read_verified_prefix(state, object, MAX_TEXT_EMBED_BYTES).await?
            else {
                return Ok(ObjectEmbedding::Changed);
            };
            let snippet: String = String::from_utf8_lossy(&bytes)
                .chars()
                .take(MAX_TEXT_EMBED_CHARS)
                .collect();
            let trimmed = snippet.trim();
            if !trimmed.is_empty() {
                let vec = self.embed_document_text(display_name, trimmed).await?;
                return Ok(ObjectEmbedding::Vector(vec));
            }
        }

        Ok(ObjectEmbedding::NoContent)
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
pub(crate) async fn read_verified_prefix(
    state: &AppState,
    object: &ObjectVersion,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, String> {
    let reader = state.reader();
    let object = object.clone();
    tokio::task::spawn_blocking(move || read_verified_prefix_blocking(&reader, &object, max_bytes))
        .await
        .map_err(|e| format!("verified read join failed: {e}"))?
}

/// [`read_verified_prefix`] for code that already runs on a blocking thread.
/// `None` means the name no longer refers to this content.
pub(crate) fn read_verified_prefix_blocking(
    reader: &lg_core::EngineReader,
    object: &ObjectVersion,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, String> {
    if object.size == 0 {
        return Ok(Some(Vec::new()));
    }
    let end = object.size.min(max_bytes).saturating_sub(1);
    let Some(plan) = reader
        .read_plan(&object.name)
        .map_err(|e| format!("failed to build read plan: {e}"))?
    else {
        return Ok(None);
    };
    if plan.head.content_hash != object.content_hash {
        return Ok(None);
    }
    let mut out = Vec::with_capacity((end as usize).saturating_add(1).min(64 * 1024));
    reader
        .blob_reader()
        .stream_range(&plan, 0, end, &mut out)
        .map_err(|e| format!("verified prefix read failed: {e}"))?;
    Ok(Some(out))
}

/// Decode a photo, make it smaller with `shrink`, and turn it upright, in that
/// order: turning is cheaper on the small image.
///
/// A file of a few kilobytes can claim to be a hundred million pixels, so what
/// all decoding together may use is limited. Blocks until there is room; an
/// image that could never fit is an [`image::ImageError::Limits`].
pub(crate) fn decode_photo(
    bytes: &[u8],
    shrink: impl FnOnce(image::DynamicImage) -> image::DynamicImage,
) -> image::ImageResult<image::DynamicImage> {
    static MEMORY: DecodeMemory = DecodeMemory::new(DECODE_MEMORY);

    let reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let format = reader.format();
    let mut decoder = reader.into_decoder()?;
    let needed = decoder
        .total_bytes()
        .saturating_mul(decode_overhead(format, bytes));
    let _memory = MEMORY.claim(needed)?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut small = shrink(image::DynamicImage::from_decoder(decoder)?);
    small.apply_orientation(orientation);
    Ok(small)
}

/// Memory for decoded images, over everything that decodes them. Enough for a
/// photo of 170 megapixels.
const DECODE_MEMORY: u64 = 512 * 1024 * 1024;

/// How many times the size of the decoded image decoding it takes. Measured:
/// a progressive JPEG is kept as coefficients until its last scan, and a WebP
/// as a second picture in other colours.
fn decode_overhead(format: Option<image::ImageFormat>, bytes: &[u8]) -> u64 {
    match format {
        Some(image::ImageFormat::Png) => 1,
        Some(image::ImageFormat::Jpeg) if is_baseline_jpeg(bytes) => 1,
        _ => 3,
    }
}

/// Whether the first frame header of a JPEG says it is decoded in one go.
fn is_baseline_jpeg(bytes: &[u8]) -> bool {
    let mut at = 2;
    while let Some(&[0xff, marker, high, low]) = bytes.get(at..at + 4) {
        match marker {
            0xc0 | 0xc1 => return true,
            // The other frame headers. C4, C8 and CC are not among them.
            0xc2 | 0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => return false,
            // Padding before a marker.
            0xff => at += 1,
            _ => at += 2 + usize::from(u16::from_be_bytes([high, low])),
        }
    }
    false
}

/// Memory shared by whoever claims some of it, first come, first served.
struct DecodeMemory {
    limit: u64,
    turn: SyncMutex<()>,
    used: SyncMutex<u64>,
    freed: parking_lot::Condvar,
}

struct Claimed<'a> {
    memory: &'a DecodeMemory,
    bytes: u64,
}

impl DecodeMemory {
    const fn new(limit: u64) -> Self {
        DecodeMemory {
            limit,
            turn: parking_lot::const_mutex(()),
            used: parking_lot::const_mutex(0),
            freed: parking_lot::Condvar::new(),
        }
    }

    fn claim(&self, bytes: u64) -> image::ImageResult<Claimed<'_>> {
        if bytes > self.limit {
            return Err(image::ImageError::Limits(
                image::error::LimitError::from_kind(
                    image::error::LimitErrorKind::InsufficientMemory,
                ),
            ));
        }
        // Without turns, small images could keep a large one waiting for ever.
        let _turn = self.turn.lock();
        let mut used = self.used.lock();
        while *used + bytes > self.limit {
            self.freed.wait(&mut used);
        }
        *used += bytes;
        Ok(Claimed {
            memory: self,
            bytes,
        })
    }
}

impl Drop for Claimed<'_> {
    fn drop(&mut self) {
        *self.memory.used.lock() -= self.bytes;
        self.memory.freed.notify_one();
    }
}

/// Decode an image, turn it upright, and re-encode it as a JPEG whose longest
/// edge is at most `max_edge`. Returns `None` if it cannot be decoded.
///
/// Phones store portrait photos sideways plus an EXIF orientation tag. Models
/// see only pixels, so a photo sent without applying the tag is sideways.
pub(crate) async fn upright_jpeg(bytes: Vec<u8>, max_edge: u32) -> Option<Vec<u8>> {
    tokio::task::spawn_blocking(move || {
        let small = decode_photo(&bytes, |img| {
            if img.width() > max_edge || img.height() > max_edge {
                img.resize(max_edge, max_edge, FilterType::Triangle)
            } else {
                img
            }
        });
        let rgb = small.ok()?.to_rgb8();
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

pub(crate) fn is_embeddable_image(name: &str) -> bool {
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

/// Keep the best-scoring tags that satisfy `rule`.
fn select_tags(mut scored: Vec<(&'static str, f32)>, rule: TagRule) -> Vec<(&'static str, f32)> {
    let cutoff = match rule {
        TagRule::Absolute(min) => min,
        TagRule::AboveMean(margin) => {
            let sum: f32 = scored.iter().map(|(_, score)| score).sum();
            sum / scored.len().max(1) as f32 + margin
        }
    };
    scored.retain(|(_, score)| *score >= cutoff);
    scored.sort_by(|a, b| b.1.total_cmp(&a.1));
    scored.truncate(MAX_TAGS_PER_OBJECT);
    scored
}

/// What a [`Ranking`] looks for.
pub(crate) struct RankQuery<'a> {
    pub(crate) lexical_query_lower: Option<&'a str>,
    pub(crate) mode: SearchMode,
    pub(crate) min_score: f32,
    /// Similarity of each content to the query. Contents without a vector are
    /// missing, and so is everything when the query was not embedded.
    pub(crate) scores: HashMap<Blake3, f32>,
    /// Contents with the wanted smart tag, if the listing asks for one.
    pub(crate) tagged: Option<HashSet<Blake3>>,
}

/// Picks the best `limit` of the objects offered to it, fusing semantic scores
/// with filename matches. It holds only a few times `limit` objects, so the
/// size of the library does not matter. Offer them in name order: that is the
/// order of the result when there is nothing to rank by.
pub(crate) struct Ranking<'a> {
    query: RankQuery<'a>,
    limit: usize,
    hits: Vec<RankedObject>,
}

impl<'a> Ranking<'a> {
    pub(crate) fn new(query: RankQuery<'a>, limit: usize) -> Self {
        Self {
            query,
            limit,
            hits: Vec::new(),
        }
    }

    fn by_score(&self) -> bool {
        self.query.mode != SearchMode::Lexical && self.query.lexical_query_lower.is_some()
    }

    /// True once no later object can change the result.
    pub(crate) fn is_complete(&self) -> bool {
        !self.by_score() && self.hits.len() >= self.limit
    }

    pub(crate) fn offer(&mut self, object: ObjectVersion) {
        let query = &self.query;
        let hash = &object.content_hash;
        if query.tagged.as_ref().is_some_and(|t| !t.contains(hash)) {
            return;
        }
        let score = if let Some(needle) = query.lexical_query_lower {
            let semantic = query.scores.get(hash).copied();
            let named = contains_ignore_ascii_case(strip_user_prefix(&object.name), needle);
            match query.mode {
                SearchMode::Lexical if named => None,
                // A filename match is always kept, and boosted even below the
                // cutoff so raising the cutoff cannot demote it. Without a
                // vector there is no score to report, only a rank.
                SearchMode::Hybrid if named => semantic.map(|s| (s + LEXICAL_BOOST).min(1.0)),
                SearchMode::Lexical => return,
                SearchMode::Hybrid | SearchMode::Semantic => match semantic {
                    Some(s) if s >= query.min_score => Some(s),
                    _ => return,
                },
            }
        } else {
            None
        };
        self.hits.push(RankedObject {
            version: object,
            score,
        });
        if self.hits.len() >= self.limit.saturating_mul(2).max(1024) {
            self.keep_best();
        }
    }

    fn keep_best(&mut self) {
        if self.by_score() {
            // Only filename matches lack a score here; rank them like a boosted
            // hit at the cutoff, above typical semantic-only hits.
            let unscored = self.query.min_score + LEXICAL_BOOST;
            self.hits.sort_by(|a, b| {
                let sa = a.score.unwrap_or(unscored);
                let sb = b.score.unwrap_or(unscored);
                sb.total_cmp(&sa)
                    .then_with(|| a.version.name.cmp(&b.version.name))
            });
        }
        self.hits.truncate(self.limit);
    }

    pub(crate) fn finish(mut self) -> Vec<RankedObject> {
        self.keep_best();
        self.hits
    }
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

pub(crate) struct RankedObject {
    pub(crate) version: ObjectVersion,
    pub(crate) score: Option<f32>,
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

    /// Red-left, blue-right JPEG whose EXIF orientation says "rotate 90 CW".
    fn sideways_jpeg() -> Vec<u8> {
        let img = image::RgbImage::from_fn(64, 32, |x, _| {
            image::Rgb(if x < 32 { [255, 0, 0] } else { [0, 0, 255] })
        });
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95)
            .encode_image(&img)
            .unwrap();
        let exif: &[u8] = &[
            0xff, 0xe1, 0x00, 0x22, b'E', b'x', b'i', b'f', 0, 0, // APP1, length 34
            b'M', b'M', 0, 42, 0, 0, 0, 8, // big-endian TIFF header
            0, 1, // one entry: Orientation (0x0112), SHORT, count 1, value 6
            0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0, 0, 0, 0, 0,
        ];
        jpeg.splice(2..2, exif.iter().copied());
        jpeg
    }

    #[tokio::test]
    async fn photos_are_sent_upright_and_bounded() {
        let out = upright_jpeg(sideways_jpeg(), 32).await.unwrap();
        let img = image::load_from_memory(&out).unwrap().to_rgb8();
        assert_eq!(img.dimensions(), (16, 32), "portrait after rotation");
        // Rotating clockwise puts the left half on top.
        assert!(img.get_pixel(8, 4)[0] > 200, "red on top");
        assert!(img.get_pixel(8, 28)[2] > 200, "blue at the bottom");
        assert!(upright_jpeg(b"not an image".to_vec(), 32).await.is_none());
    }

    /// The header of a PNG of this size, and no pixels.
    fn png_claiming(width: u32, height: u32) -> Vec<u8> {
        let mut png = Vec::new();
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        png[16..20].copy_from_slice(&width.to_be_bytes());
        png[20..24].copy_from_slice(&height.to_be_bytes());
        let crc = png[12..29].iter().fold(u32::MAX, |crc, byte| {
            (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
                (crc >> 1) ^ (0xedb8_8320 * (crc & 1))
            })
        });
        png[29..33].copy_from_slice(&(!crc).to_be_bytes());
        png
    }

    #[test]
    fn a_small_file_cannot_claim_the_memory_of_a_huge_image() {
        let none = |_| unreachable!("it has no pixels");
        let error = decode_photo(&png_claiming(20_000, 20_000), none).unwrap_err();
        assert!(matches!(error, image::ImageError::Limits(_)), "{error:?}");
        let error = decode_photo(&png_claiming(40, 40), none).unwrap_err();
        assert!(matches!(error, image::ImageError::Decoding(_)), "{error:?}");

        // A phone's largest mode still fits, a progressive one that size not.
        let jpeg = sideways_jpeg();
        assert!(is_baseline_jpeg(&jpeg));
        let header = jpeg.windows(2).position(|two| two == [0xff, 0xc0]).unwrap();
        let mut progressive = jpeg.clone();
        progressive[header + 1] = 0xc2;
        let jpg = Some(image::ImageFormat::Jpeg);
        assert_eq!(decode_overhead(jpg, &jpeg), 1);
        assert_eq!(decode_overhead(jpg, &progressive), 3);
    }

    #[test]
    fn decoding_waits_for_memory_in_turn() {
        let memory = DecodeMemory::new(100);
        assert!(memory.claim(101).is_err());
        let first = memory.claim(60).unwrap();
        let (told, order) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let (large, small) = (told.clone(), told.clone());
            let memory = &memory;
            scope.spawn(move || {
                let _all = memory.claim(100).unwrap();
                large.send("large").unwrap();
            });
            while memory.turn.try_lock().is_some() {
                std::thread::yield_now();
            }
            // There is room for this one, but it came later.
            scope.spawn(move || {
                let _some = memory.claim(10).unwrap();
                small.send("small").unwrap();
            });
            std::thread::sleep(Duration::from_millis(50));
            assert!(order.try_recv().is_err());
            drop(first);
        });
        assert_eq!(order.iter().take(2).collect::<Vec<_>>(), ["large", "small"]);
        assert_eq!(*memory.used.lock(), 0);
    }

    const GEMMA2: &str = "google/embeddinggemma-2";

    fn object(name: &str, id: u8) -> ObjectVersion {
        ObjectVersion {
            object_id: lg_core::journal::record::ObjectId([id; 16]),
            version: 1,
            name: name.to_string(),
            size: 1,
            content_hash: Blake3::from_bytes([id; 32]),
            created_at_unix_ms: 0,
            lsn: 1,
            deleted_at_unix_ms: None,
            crypto_scheme: 0,
        }
    }

    fn ranked_names(mode: SearchMode, needle: &str, scores: &[(&str, Option<f32>)]) -> Vec<String> {
        let objects = scores.iter().enumerate();
        let objects = objects.map(|(i, (name, score))| (object(name, i as u8), *score));
        let query = RankQuery {
            lexical_query_lower: Some(needle),
            mode,
            min_score: ScoreProfile::for_model(GEMMA2, 256).min_score,
            scores: objects
                .clone()
                .filter_map(|(object, score)| Some((object.content_hash, score?)))
                .collect(),
            tagged: None,
        };
        let mut ranking = Ranking::new(query, 100);
        objects.for_each(|(object, _)| ranking.offer(object));
        let hits = ranking.finish().into_iter();
        hits.map(|hit| hit.version.name).collect()
    }

    #[test]
    fn a_ranking_keeps_the_best_however_many_are_offered() {
        let hash = |i: u32| Blake3::of(&i.to_le_bytes());
        let ranking = |mode, needle| {
            let query = RankQuery {
                lexical_query_lower: needle,
                mode,
                min_score: 0.5,
                scores: (0..5000).map(|i| (hash(i), i as f32 / 5000.0)).collect(),
                tagged: None,
            };
            let mut ranking = Ranking::new(query, 3);
            for i in 0..5000 {
                let mut object = object(&format!("{i:04}.jpg"), 0);
                object.content_hash = hash(i);
                ranking.offer(object);
                assert!(ranking.hits.len() < 1024, "the library must not pile up");
            }
            ranking
        };
        let names = |ranking: Ranking| -> Vec<String> {
            let hits = ranking.finish().into_iter();
            hits.map(|hit| hit.version.name).collect()
        };

        let semantic = ranking(SearchMode::Semantic, Some("x"));
        assert!(!semantic.is_complete(), "a later object could score higher");
        assert_eq!(names(semantic), ["4999.jpg", "4998.jpg", "4997.jpg"]);
        // A filename match in the middle outranks the best scores at the end.
        let hybrid = names(ranking(SearchMode::Hybrid, Some("4500.jpg")));
        assert_eq!(hybrid, ["4500.jpg", "4999.jpg", "4998.jpg"]);

        // Without anything to rank by, the first ones by name.
        let listed = ranking(SearchMode::Lexical, None);
        assert!(listed.is_complete());
        assert_eq!(names(listed), ["0000.jpg", "0001.jpg", "0002.jpg"]);
    }

    #[test]
    fn unrelated_objects_at_the_gemma2_baseline_are_not_results() {
        // Scores measured with the real model: ~0.58 is unrelated, ~0.75 a match.
        let scores = [
            ("a.jpg", Some(0.58)),
            ("b.jpg", Some(0.75)),
            ("c.txt", Some(0.63)),
        ];
        for mode in [SearchMode::Semantic, SearchMode::Hybrid] {
            assert_eq!(ranked_names(mode, "cat", &scores), ["b.jpg"]);
            assert!(ranked_names(mode, "zebra", &scores[..1]).is_empty());
        }
    }

    #[test]
    fn hybrid_keeps_and_boosts_filename_matches_below_the_cutoff() {
        let scores = [
            ("other.jpg", Some(0.70)),
            ("trip.jpg", Some(0.60)),
            ("trip-new.jpg", None),
            ("noise.jpg", Some(0.60)),
        ];
        assert_eq!(
            ranked_names(SearchMode::Hybrid, "trip", &scores),
            ["trip-new.jpg", "trip.jpg", "other.jpg"]
        );
    }

    #[test]
    fn cutoffs_are_calibrated_only_for_embeddinggemma_2() {
        for model in [GEMMA2, DEFAULT_EMBEDDER_MODEL, "EmbeddingGemma-2"] {
            assert_eq!(ScoreProfile::for_model(model, 128).min_score, 0.77);
            assert_eq!(ScoreProfile::for_model(model, 256).min_score, 0.67);
            assert_eq!(ScoreProfile::for_model(model, 768).min_score, 0.65);
        }
        for model in ["nomic-embed-text", "embeddinggemma-300m", ""] {
            let profile = ScoreProfile::for_model(model, 256);
            assert_eq!(profile.min_score, 0.22);
            assert_eq!(profile.tag_rule, TagRule::Absolute(0.24));
        }
    }

    #[test]
    fn tags_need_to_stand_out_from_the_object_mean() {
        let rule = ScoreProfile::for_model(GEMMA2, 256).tag_rule;
        // Everything near the baseline: no category stands out, so no tags.
        let flat = vec![("pets", 0.60), ("food", 0.58), ("code", 0.57)];
        assert!(select_tags(flat, rule).is_empty());
        let cat = vec![("food", 0.56), ("pets", 0.74), ("code", 0.55)];
        assert_eq!(select_tags(cat, rule), [("pets", 0.74)]);
        assert!(select_tags(Vec::new(), rule).is_empty());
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
