//! Optional face detection for photos, through an external HTTP face server.
//!
//! Faces are derived state. Boxes and vectors live only in the SQLite index
//! (`face_scans`, `faces`) and are never journaled or replicated, so deleting
//! `index.db` costs a rescan and nothing else. See DESIGN.md, "People".

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use lg_core::index::{Face, ObjectVersion};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::retry::{FailedLast, Progress};
use crate::search::{read_verified_prefix, upright_jpeg, MAX_IMAGE_EMBED_BYTES};
use crate::AppState;

/// Default model name: YuNet detection with SFace recognition vectors.
pub const DEFAULT_FACES_MODEL: &str = "yunet-sface";
/// Lowest similarity at which a face counts as a named person. Measured for
/// SFace on 3,200 labelled LFW pairs: 96% of same-person pairs reach it and
/// none of 1,600 different-person pairs did. OpenCV's published 0.363 finds 99%
/// but matches about 1 stranger in 1,000, which is too many in a large library.
pub const DEFAULT_MATCH_THRESHOLD: f32 = 0.45;
/// Longest image edge sent for detection. Much larger than the semantic
/// embedder's, because faces in group photos vanish at small sizes.
const FACE_IMAGE_MAX_EDGE: u32 = 1600;
/// Most faces kept per photo, best first, so a crowd cannot flood the index.
const MAX_FACES_PER_PHOTO: usize = 200;
/// Largest response accepted from the face server.
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// Longest recognition vector accepted from the face server.
const MAX_VECTOR_LEN: usize = 2048;

/// Configuration for the optional external HTTP face server.
#[derive(Debug, Clone)]
pub struct FaceConfig {
    /// Full endpoint URL, e.g. `http://127.0.0.1:8081/v1/faces`.
    pub url: String,
    /// Model identifier. Stored with every row: vectors from different models
    /// are not comparable, so changing it rescans every photo.
    pub model: String,
    /// Lowest cosine similarity at which a face counts as a named person.
    /// Depends on the model.
    pub match_threshold: f32,
    /// Optional bearer API key.
    pub api_key: Option<String>,
    /// Explicit opt-in to persist face data on encrypted vaults.
    pub allow_encrypted: bool,
    /// Per-request HTTP timeout.
    pub timeout: Duration,
}

impl FaceConfig {
    pub fn new(url: String) -> Self {
        Self {
            url,
            model: DEFAULT_FACES_MODEL.to_string(),
            match_threshold: DEFAULT_MATCH_THRESHOLD,
            api_key: None,
            allow_encrypted: false,
            timeout: Duration::from_secs(60),
        }
    }
}

/// JSON body of `GET /v1/faces/status`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct FaceStatus {
    pub enabled: bool,
    pub active: bool,
    pub encrypted_blocked: bool,
    pub model: Option<String>,
    pub scanned_count: u64,
    pub photo_count: u64,
    pub pending_count: u64,
    pub face_count: u64,
    pub indexing: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Deserialize)]
struct FacesResponse {
    faces: Vec<WireFace>,
}

#[derive(Deserialize)]
struct WireFace {
    #[serde(rename = "box")]
    rect: [f32; 4],
    score: f32,
    embedding: Vec<f32>,
}

/// Runtime coordinator for face scanning.
pub struct FaceService {
    /// Present only when face scanning may run.
    active: Option<(FaceConfig, reqwest::Client)>,
    configured_model: Option<String>,
    encrypted_blocked: bool,
    notify: Arc<Notify>,
    indexing: AtomicBool,
    last_error: Mutex<Option<String>>,
    failed: FailedLast,
    /// Held while matches are computed and written, so an older result can
    /// never replace a newer one. Take it before the engine lock.
    matching: Mutex<()>,
}

impl FaceService {
    pub fn new(config: Option<FaceConfig>, vault_encrypted: bool) -> Self {
        let encrypted_blocked = config
            .as_ref()
            .is_some_and(|cfg| vault_encrypted && !cfg.allow_encrypted);
        let configured_model = config.as_ref().map(|cfg| cfg.model.clone());
        let active = config.filter(|_| !encrypted_blocked).and_then(|cfg| {
            let client = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .timeout(cfg.timeout)
                .build()
                .ok()?;
            Some((cfg, client))
        });
        Self {
            active,
            configured_model,
            encrypted_blocked,
            notify: Arc::new(Notify::new()),
            indexing: AtomicBool::new(false),
            last_error: Mutex::new(None),
            failed: FailedLast::default(),
            matching: Mutex::new(()),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub fn encrypted_blocked(&self) -> bool {
        self.encrypted_blocked
    }

    /// Model whose rows are current, if face scanning is active.
    pub fn model(&self) -> Option<&str> {
        self.active.as_ref().map(|(cfg, _)| cfg.model.as_str())
    }

    /// Model and similarity cutoff for matching people, if active.
    pub(crate) fn matcher(&self) -> Option<(&str, f32)> {
        self.active
            .as_ref()
            .map(|(cfg, _)| (cfg.model.as_str(), cfg.match_threshold))
    }

    pub(crate) fn matching(&self) -> &Mutex<()> {
        &self.matching
    }

    /// Wake the background scanner after a commit or a rescan request.
    pub fn notify_work(&self) {
        if self.is_active() {
            self.notify.notify_one();
        }
    }

    pub fn notifier(&self) -> Arc<Notify> {
        self.notify.clone()
    }

    pub fn status(&self, reader: &lg_core::EngineReader) -> FaceStatus {
        let mut status = FaceStatus {
            enabled: self.configured_model.is_some(),
            active: self.is_active(),
            encrypted_blocked: self.encrypted_blocked,
            model: self.configured_model.clone(),
            indexing: self.indexing.load(Ordering::Relaxed),
            last_error: self.last_error.lock().clone(),
            ..FaceStatus::default()
        };
        if let Some(model) = self.model() {
            match reader.face_stats(model) {
                Ok(stats) => {
                    status.scanned_count = stats.scanned;
                    status.photo_count = stats.photos;
                    status.pending_count = stats.photos.saturating_sub(stats.scanned);
                    status.face_count = stats.faces;
                }
                Err(e) => status.last_error = Some(format!("failed to read face stats: {e}")),
            }
        }
        status
    }

    /// Scan up to `limit` pending photos, starting no new one after `time`, and
    /// match them with the named people.
    ///
    /// Stops at the first server or storage error, so an offline face server
    /// is not hammered. That photo stays pending and is retried after the rest.
    pub async fn scan_pending_batch(
        &self,
        state: &AppState,
        limit: usize,
        time: Option<Duration>,
    ) -> Result<Progress, String> {
        let Some((cfg, client)) = &self.active else {
            return Ok(Progress::default());
        };
        if self.indexing.swap(true, Ordering::AcqRel) {
            return Ok(Progress::default());
        }
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _reset = Reset(&self.indexing);

        let result = scan_batch(cfg, client, state, limit, time, &self.failed).await;
        // Also after a failed scan: matching needs no face server, and this is
        // what finishes an edit that was interrupted.
        let worker = state.clone();
        let matched =
            tokio::task::spawn_blocking(move || crate::people::match_all_accounts(&worker))
                .await
                .map_err(|e| format!("matching task failed: {e}"))
                .and_then(|res| res.map_err(|e| format!("matching people failed: {e}")));
        let result = result.and_then(|progress| matched.map(|()| progress));
        *self.last_error.lock() = result.as_ref().err().cloned();
        result
    }
}

async fn scan_batch(
    cfg: &FaceConfig,
    client: &reqwest::Client,
    state: &AppState,
    limit: usize,
    time: Option<Duration>,
    failed: &FailedLast,
) -> Result<Progress, String> {
    let reader = state.reader();
    let model = cfg.model.clone();
    let window = failed.window(limit);
    let photos = tokio::task::spawn_blocking(move || reader.unscanned_live_photos(&model, window))
        .await
        .map_err(|e| format!("index reader join failed: {e}"))?
        .map_err(|e| format!("failed to list unscanned photos: {e}"))?;

    let photos = failed.next_batch(photos, window, limit);
    let mut progress = Progress {
        done: 0,
        more: photos.len() == limit,
    };
    let started = Instant::now();
    for photo in photos {
        if time.is_some_and(|time| started.elapsed() >= time) {
            progress.more = true;
            break;
        }
        let faces = match scan_photo(cfg, client, state, &photo).await {
            Ok(Some(faces)) => faces,
            // The name was deleted or overwritten since it was listed.
            Ok(None) => continue,
            Err(e) => {
                failed.record_failure(photo.content_hash);
                return Err(e);
            }
        };
        let engine = state.engine();
        let model = cfg.model.clone();
        tokio::task::spawn_blocking(move || {
            engine.lock().put_faces(photo.content_hash, &model, &faces)
        })
        .await
        .map_err(|e| format!("face write task failed: {e}"))?
        .map_err(|e| format!("failed to persist faces: {e}"))?;
        failed.record_success(photo.content_hash);
        progress.done += 1;
    }
    Ok(progress)
}

/// Face data deleted per index transaction, so uploads are not held up.
const PRUNE_BATCH: usize = 256;

/// Delete derived face data whose photo is no longer live, returning the number
/// of scans dropped. Blocking. The engine is locked only to delete, and not at
/// all when there is nothing to delete.
pub fn prune(state: &AppState) -> lg_core::Result<u64> {
    let dead = state.reader().dead_faces()?;
    let engine = state.engine();
    let mut scans = 0;
    for photos in dead.photos.chunks(PRUNE_BATCH) {
        scans += engine.lock().prune_faces(photos)?;
    }
    for matches in dead.matches.chunks(PRUNE_BATCH) {
        engine.lock().prune_face_matches(matches)?;
    }
    Ok(scans)
}

/// Faces in one photo, empty when it can never be scanned, or `None` when the
/// name no longer refers to this content.
async fn scan_photo(
    cfg: &FaceConfig,
    client: &reqwest::Client,
    state: &AppState,
    photo: &ObjectVersion,
) -> Result<Option<Vec<Face>>, String> {
    if photo.size > MAX_IMAGE_EMBED_BYTES {
        return Ok(Some(Vec::new()));
    }
    let Some(bytes) = read_verified_prefix(state, photo, MAX_IMAGE_EMBED_BYTES).await? else {
        return Ok(None);
    };
    let Some(jpeg) = upright_jpeg(bytes, FACE_IMAGE_MAX_EDGE).await else {
        return Ok(Some(Vec::new()));
    };

    let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
    let mut request = client.post(&cfg.url).json(&serde_json::json!({
        "model": cfg.model,
        "image": format!("data:image/jpeg;base64,{b64}"),
    }));
    if let Some(key) = &cfg.api_key {
        request = request.bearer_auth(key);
    }
    let mut response = request
        .send()
        .await
        .map_err(|e| format!("face server request failed: {e}"))?;
    let status = response.status();
    if status == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
        return Ok(Some(Vec::new()));
    }
    if !status.is_success() {
        return Err(format!("face server returned HTTP {status}"));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("face server response failed: {e}"))?
    {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err("face server response is too large".to_string());
        }
        body.extend_from_slice(&chunk);
    }
    let parsed: FacesResponse = serde_json::from_slice(&body)
        .map_err(|e| format!("invalid face server JSON response: {e}"))?;
    validate_faces(parsed.faces).map(Some)
}

/// Check and normalize server output before any of it reaches the index.
fn validate_faces(wire: Vec<WireFace>) -> Result<Vec<Face>, String> {
    let dim = wire.first().map_or(0, |f| f.embedding.len());
    let mut faces = Vec::with_capacity(wire.len());
    for face in wire {
        let [x, y, w, h] = face.rect;
        if !face.rect.iter().all(|v| v.is_finite()) || !face.score.is_finite() {
            return Err("face server returned a non-finite box or score".to_string());
        }
        // Detectors may place part of a box outside the image; keep the inside.
        let (left, top) = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
        let (right, bottom) = ((x + w).clamp(0.0, 1.0), (y + h).clamp(0.0, 1.0));
        if right <= left || bottom <= top {
            continue;
        }
        if face.embedding.len() != dim || dim == 0 || dim > MAX_VECTOR_LEN {
            return Err("face server returned an unusable vector length".to_string());
        }
        let norm = face.embedding.iter().map(|v| v * v).sum::<f32>().sqrt();
        if !norm.is_finite() || norm < 1e-6 {
            return Err("face server returned a zero or non-finite vector".to_string());
        }
        faces.push(Face {
            rect: [left, top, right - left, bottom - top],
            score: face.score.clamp(0.0, 1.0),
            vec: face.embedding.iter().map(|v| v / norm).collect(),
        });
    }
    faces.sort_by(|a, b| b.score.total_cmp(&a.score));
    faces.truncate(MAX_FACES_PER_PHOTO);
    Ok(faces)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire(rect: [f32; 4], score: f32, embedding: Vec<f32>) -> WireFace {
        WireFace {
            rect,
            score,
            embedding,
        }
    }

    #[test]
    fn faces_are_clipped_normalized_and_sorted_best_first() {
        let faces = validate_faces(vec![
            wire([-0.1, 0.5, 0.3, 0.7], 0.8, vec![3.0, 4.0]),
            wire([0.2, 0.2, 0.1, 0.1], 0.9, vec![0.0, 2.0]),
            wire([1.2, 0.2, 0.1, 0.1], 0.9, vec![1.0, 0.0]),
        ])
        .unwrap();
        assert_eq!(faces.len(), 2, "a box outside the image is dropped");
        assert_eq!(faces[0].vec, [0.0, 1.0]);
        assert_eq!(faces[1].vec, [0.6, 0.8]);
        let [x, y, w, h] = faces[1].rect;
        assert_eq!((x, y, h), (0.0, 0.5, 0.5));
        assert!((w - 0.2).abs() < 1e-6);
    }

    #[test]
    fn malformed_server_output_is_rejected() {
        let ok = [0.1, 0.1, 0.2, 0.2];
        for bad in [
            vec![wire([f32::NAN, 0.1, 0.2, 0.2], 0.9, vec![1.0])],
            vec![wire(ok, f32::INFINITY, vec![1.0])],
            vec![wire(ok, 0.9, vec![])],
            vec![wire(ok, 0.9, vec![0.0, 0.0])],
            vec![wire(ok, 0.9, vec![f32::NAN, 1.0])],
            vec![wire(ok, 0.9, vec![1.0; MAX_VECTOR_LEN + 1])],
            vec![wire(ok, 0.9, vec![1.0]), wire(ok, 0.9, vec![1.0, 1.0])],
        ] {
            assert!(validate_faces(bad).is_err());
        }
        assert!(validate_faces(Vec::new()).unwrap().is_empty());
    }

    #[test]
    fn a_crowd_is_capped_to_the_best_faces() {
        let crowd = (0..300)
            .map(|i| wire([0.1, 0.1, 0.1, 0.1], i as f32 / 300.0, vec![1.0]))
            .collect();
        let faces = validate_faces(crowd).unwrap();
        assert_eq!(faces.len(), MAX_FACES_PER_PHOTO);
        assert!(faces[MAX_FACES_PER_PHOTO - 1].score > 0.3);
    }
}
