//! Handlers.
//!
//! Every engine call runs on a blocking task. Uploads stream through a bounded
//! channel into the engine; downloads stream back out of one.
//!
//! On downloads, `Content-Length` is always set from the manifest. That is not
//! decoration: chunks are verified as they are served, so damage found partway
//! through can only manifest as a short body. With the length declared, the
//! client detects the truncation instead of accepting a silently incomplete
//! object. HTTP gives no way to retract a 200 once it is sent, and serving
//! unverified bytes to avoid that is the one thing this design refuses to do.

use std::io;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use http_body_util::BodyExt;
use lg_core::engine::Committed;
use lg_core::journal::{Body as JournalBody, Record};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::mpsc;

use crate::api_error::{ApiError, ApiResult};
use crate::body::{ChannelReader, CHANNEL_DEPTH};
use crate::metrics::Metrics;
use crate::{AppState, DaemonEngine};

/// Header carrying a client idempotency token.
pub const IDEMPOTENCY_HEADER: &str = "x-lg-idempotency-key";

#[derive(Debug, Serialize)]
pub struct ObjectResponse {
    pub name: String,
    pub object_id: String,
    pub version: u64,
    pub size: u64,
    pub content_hash: String,
    pub lsn: u64,
    pub deduplicated: bool,
}

impl From<Committed> for ObjectResponse {
    fn from(c: Committed) -> Self {
        ObjectResponse {
            object_id: hex16(&c.object_id.0),
            name: c.name,
            version: c.version,
            size: c.size,
            content_hash: c.content_hash.to_hex(),
            lsn: c.lsn,
            deduplicated: c.deduplicated,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub prefix: String,
    pub after: Option<String>,
    pub limit: Option<usize>,
}

const DASHBOARD_HTML: &str = include_str!("dashboard.html");

pub async fn dashboard() -> Response {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        DASHBOARD_HTML,
    )
        .into_response()
}

pub async fn health(State(state): State<AppState>) -> ApiResult<Response> {
    state.metrics().requests.fetch_add(1, RELAXED);

    let engine = state.engine();
    let (next_lsn, sessions) = blocking(move || {
        let guard = engine_lock(&engine)?;
        Ok((guard.next_lsn(), guard.sessions()?.len()))
    })
    .await?;

    let is_follower = state.config().follow.is_some();
    let role = if is_follower { "follower" } else { "primary" };
    let durability = if is_follower {
        "replicated-follower: replicating from primary"
    } else {
        "single-node: corruption is detected, not repairable. Add a second node for redundancy."
    };

    Ok(Json(json!({
        "status": "ok",
        "role": role,
        "primary_url": state.config().follow.as_ref().map(|f| &f.primary_url),
        "node_id": state.node_id().to_string(),
        "uptime_seconds": state.uptime_secs(),
        "next_lsn": next_lsn,
        "uploads_in_flight": sessions,
        "durability": durability,
    }))
    .into_response())
}

pub async fn metrics(State(state): State<AppState>) -> Response {
    state.metrics().requests.fetch_add(1, RELAXED);
    let body = state
        .metrics()
        .render(&state.node_id().to_string(), state.uptime_secs());
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], body).into_response()
}

pub async fn list_objects(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let limit = query.limit.unwrap_or(1000).clamp(1, 10_000);
    let engine = state.engine();
    let details = blocking(move || {
        let guard = engine_lock(&engine)?;
        Ok(guard.list_details(&query.prefix, query.after.as_deref(), limit)?)
    })
    .await?;

    let names: Vec<String> = details.iter().map(|d| d.name.clone()).collect();
    let objects: Vec<serde_json::Value> = details
        .iter()
        .map(|d| {
            json!({
                "name": d.name,
                "size": d.size,
                "version": d.version,
                "content_hash": d.content_hash.to_hex(),
                "created_at_unix_ms": d.created_at_unix_ms,
            })
        })
        .collect();

    let next = if names.len() == limit {
        names.last().cloned()
    } else {
        None
    };

    Ok(Json(json!({ "names": names, "objects": objects, "next_after": next })).into_response())
}

fn check_writable(state: &AppState) -> ApiResult<()> {
    if let Some(follow) = &state.config().follow {
        return Err(ApiError::read_only_replica(Some(&follow.primary_url)));
    }
    Ok(())
}

pub async fn put_object(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    check_writable(&state)?;
    state.metrics().requests.fetch_add(1, RELAXED);
    validate_name(&name)?;

    let token = headers
        .get(IDEMPOTENCY_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(CHANNEL_DEPTH);
    let engine = state.engine();
    let task_name = name.clone();

    // Start the consumer first: the channel is bounded, so the producer below
    // needs somebody draining it.
    let commit = tokio::task::spawn_blocking(move || -> Result<Committed, ApiError> {
        let mut guard = engine_lock(&engine)?;
        let reader = ChannelReader::new(rx);
        let committed = match token {
            Some(token) => guard.put_idempotent(&task_name, &token, reader)?,
            None => guard.put(&task_name, reader)?,
        };
        Ok(committed)
    });

    let mut body = body;
    let mut bytes_in = 0u64;
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(frame) => {
                if let Ok(data) = frame.into_data() {
                    bytes_in += data.len() as u64;
                    if tx.send(Ok(data)).await.is_err() {
                        // The engine stopped reading, which means it failed.
                        // Its error is the one worth reporting.
                        break;
                    }
                }
            }
            Err(e) => {
                let _ = tx.send(Err(io::Error::other(e.to_string()))).await;
                break;
            }
        }
    }
    drop(tx);

    let committed = commit.await.map_err(|_| ApiError::engine_unusable())??;

    push_sync_replication(&state, committed.lsn).await?;

    Metrics::incr(&state.metrics().puts, 1);
    Metrics::incr(&state.metrics().bytes_in, bytes_in);

    Ok((StatusCode::CREATED, Json(ObjectResponse::from(committed))).into_response())
}

pub async fn get_object(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let engine = state.engine();
    let task_name = name.clone();

    let (plan, blob_reader) = blocking(move || {
        let guard = engine_lock(&engine)?;
        let plan = guard.read_plan(&task_name)?;
        let reader = guard.blob_reader();
        Ok((plan, reader))
    })
    .await?;

    let Some(plan) = plan else {
        return Err(ApiError::not_found(format!("no live object named {name}")));
    };
    let head = plan.head.clone();

    let range_header = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(CHANNEL_DEPTH);

    if let Some(range_raw) = range_header {
        match parse_range(&range_raw, head.size) {
            Some(Ok((start, end))) => {
                let range_len = end - start + 1;
                tokio::task::spawn_blocking(move || {
                    let mut writer = ChannelWriter { tx };
                    if let Err(e) = blob_reader.stream_range(&plan, start, end, &mut writer) {
                        let _ = writer
                            .tx
                            .blocking_send(Err(io::Error::other(e.to_string())));
                    }
                });

                Metrics::incr(&state.metrics().gets, 1);
                Metrics::incr(&state.metrics().bytes_out, range_len);

                let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
                let mut response = Body::from_stream(stream).into_response();
                *response.status_mut() = StatusCode::PARTIAL_CONTENT;
                apply_object_headers(response.headers_mut(), &head);
                set_header(
                    response.headers_mut(),
                    "content-length",
                    range_len.to_string(),
                );
                set_header(
                    response.headers_mut(),
                    "content-range",
                    format!("bytes {start}-{end}/{}", head.size),
                );
                return Ok(response);
            }
            _ => {
                let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                set_header(
                    response.headers_mut(),
                    "content-range",
                    format!("bytes */{}", head.size),
                );
                set_header(response.headers_mut(), "accept-ranges", "bytes".to_string());
                return Ok(response);
            }
        }
    }

    tokio::task::spawn_blocking(move || {
        let mut writer = ChannelWriter { tx };
        if let Err(e) = blob_reader.stream(&plan, &mut writer) {
            // Verification failed partway. The response is already committed to
            // a 200, so the body simply stops short of Content-Length and the
            // client rejects it.
            let _ = writer
                .tx
                .blocking_send(Err(io::Error::other(e.to_string())));
        }
    });

    Metrics::incr(&state.metrics().gets, 1);
    Metrics::incr(&state.metrics().bytes_out, head.size);

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let mut response = Body::from_stream(stream).into_response();
    *response.status_mut() = StatusCode::OK;
    apply_object_headers(response.headers_mut(), &head);
    Ok(response)
}

pub async fn head_object(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let Some(head) = head_of(&state, &name).await? else {
        return Err(ApiError::not_found(format!("no live object named {name}")));
    };

    let mut response = StatusCode::OK.into_response();
    apply_object_headers(response.headers_mut(), &head);
    Ok(response)
}

pub async fn delete_object(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    check_writable(&state)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let engine = state.engine();
    let maybe_lsn = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        Ok(guard.delete_with_lsn(&name)?)
    })
    .await?;

    if let Some(lsn) = maybe_lsn {
        push_sync_replication(&state, lsn).await?;
        Metrics::incr(&state.metrics().deletes, 1);
        Ok(StatusCode::NO_CONTENT.into_response())
    } else {
        Err(ApiError::not_found("no live object by that name"))
    }
}

// ---- session upload handlers ----

#[derive(Debug, Deserialize)]
pub struct CreateSessionRequest {
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct CreateSessionResponse {
    pub session_id: String,
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct StageChunkResponse {
    pub session_id: String,
    pub seq: u32,
    pub hash: String,
    pub len: u32,
}

#[derive(Debug, Serialize)]
pub struct SessionStatusResponse {
    pub session_id: String,
    pub name: String,
    pub bytes: u64,
    pub chunk_count: usize,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

pub async fn create_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateSessionRequest>,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    check_writable(&state)?;
    validate_name(&req.name)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let engine = state.engine();
    let name = req.name.clone();
    let session_id = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        Ok(guard.create_upload_session(&name)?)
    })
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(CreateSessionResponse {
            session_id,
            name: req.name,
        }),
    )
        .into_response())
}

pub async fn stage_chunk(
    State(state): State<AppState>,
    Path((session_id, seq)): Path<(String, u32)>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    check_writable(&state)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(CHANNEL_DEPTH);
    let engine = state.engine();
    let id = session_id.clone();

    let stage = tokio::task::spawn_blocking(move || -> Result<(lg_core::Blake3, u32), ApiError> {
        let mut guard = engine_lock(&engine)?;
        let reader = ChannelReader::new(rx);
        Ok(guard.stage_upload_chunk(&id, seq, reader)?)
    });

    let mut body = body;
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(frame) => {
                if let Ok(data) = frame.into_data() {
                    if tx.send(Ok(data)).await.is_err() {
                        break;
                    }
                }
            }
            Err(e) => {
                let _ = tx.send(Err(io::Error::other(e.to_string()))).await;
                break;
            }
        }
    }
    drop(tx);

    let (hash, len) = stage.await.map_err(|_| ApiError::engine_unusable())??;

    Ok(Json(StageChunkResponse {
        session_id,
        seq,
        hash: hash.to_hex(),
        len,
    })
    .into_response())
}

pub async fn get_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let engine = state.engine();
    let id = session_id.clone();
    let (session, chunks) = blocking(move || {
        let guard = engine_lock(&engine)?;
        let sess = guard.session(&id)?;
        let chunks = guard.session_chunks(&id)?;
        Ok((sess, chunks))
    })
    .await?;

    let Some(sess) = session else {
        return Err(ApiError::not_found("upload session not found"));
    };

    Ok(Json(SessionStatusResponse {
        session_id: sess.session_id,
        name: sess.name,
        bytes: sess.bytes,
        chunk_count: chunks.len(),
        created_at_unix_ms: sess.created_at_unix_ms,
        updated_at_unix_ms: sess.updated_at_unix_ms,
    })
    .into_response())
}

pub async fn commit_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    check_writable(&state)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let engine = state.engine();
    let id = session_id.clone();
    let committed = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        Ok(guard.commit_upload_session(&id, Vec::new())?)
    })
    .await?;

    push_sync_replication(&state, committed.lsn).await?;

    Metrics::incr(&state.metrics().puts, 1);
    Metrics::incr(&state.metrics().bytes_in, committed.size);

    Ok((StatusCode::CREATED, Json(ObjectResponse::from(committed))).into_response())
}

pub async fn abort_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    check_writable(&state)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let engine = state.engine();
    let id = session_id.clone();
    let aborted = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        Ok(guard.abort_upload_session(&id)?)
    })
    .await?;

    if aborted {
        Ok(StatusCode::NO_CONTENT.into_response())
    } else {
        Err(ApiError::not_found("upload session not found"))
    }
}

// ---- helpers ----

const RELAXED: std::sync::atomic::Ordering = std::sync::atomic::Ordering::Relaxed;

/// A blocking writer feeding the response stream.
struct ChannelWriter {
    tx: mpsc::Sender<io::Result<Bytes>>,
}

impl io::Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tx
            .blocking_send(Ok(Bytes::copy_from_slice(buf)))
            .map_err(|_| io::Error::other("client disconnected"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn authorize(state: &AppState, headers: &HeaderMap) -> ApiResult<()> {
    let value = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    state.authorize(value).inspect_err(|_| {
        Metrics::incr(&state.metrics().errors, 1);
    })
}

/// Names are the caller's, but a few shapes cannot be stored coherently.
fn validate_name(name: &str) -> ApiResult<()> {
    if name.is_empty() {
        return Err(ApiError::bad_request("an object name is required"));
    }
    if name.len() > 1024 {
        return Err(ApiError::bad_request(
            "object names are limited to 1024 bytes",
        ));
    }
    if name.contains('\0') {
        return Err(ApiError::bad_request("object names may not contain nul"));
    }
    for segment in name.split('/') {
        if segment == ".." {
            return Err(ApiError::bad_request(
                "object names may not contain '..' path segments",
            ));
        }
    }
    Ok(())
}

async fn head_of(state: &AppState, name: &str) -> ApiResult<Option<lg_core::index::ObjectVersion>> {
    let engine = state.engine();
    let name = name.to_string();
    blocking(move || {
        let guard = engine_lock(&engine)?;
        Ok(guard.head(&name)?)
    })
    .await
}

fn set_header(headers: &mut HeaderMap, key: &'static str, value: String) {
    if let Ok(value) = value.parse() {
        headers.insert(key, value);
    }
}

fn apply_object_headers(headers: &mut HeaderMap, head: &lg_core::index::ObjectVersion) {
    set_header(headers, "content-length", head.size.to_string());
    set_header(
        headers,
        "content-type",
        "application/octet-stream".to_string(),
    );
    set_header(
        headers,
        "etag",
        format!("\"{}\"", head.content_hash.to_hex()),
    );
    set_header(headers, "x-lg-version", head.version.to_string());
    set_header(headers, "x-lg-object-id", hex16(&head.object_id.0));
    set_header(headers, "x-lg-lsn", head.lsn.to_string());
    set_header(headers, "accept-ranges", "bytes".to_string());
}

fn parse_range(range_header: &str, total_size: u64) -> Option<Result<(u64, u64), ()>> {
    let range_str = range_header.strip_prefix("bytes=")?;
    if range_str.contains(',') {
        return Some(Err(()));
    }
    if let Some((start_str, end_str)) = range_str.split_once('-') {
        if start_str.is_empty() {
            let suffix: u64 = end_str.parse().ok()?;
            if suffix == 0 || total_size == 0 {
                return Some(Err(()));
            }
            let start = total_size.saturating_sub(suffix);
            let end = total_size.saturating_sub(1);
            Some(Ok((start, end)))
        } else {
            let start: u64 = start_str.parse().ok()?;
            if total_size == 0 || start >= total_size {
                return Some(Err(()));
            }
            let end = if end_str.is_empty() {
                total_size.saturating_sub(1)
            } else {
                let parsed_end: u64 = end_str.parse().ok()?;
                parsed_end.min(total_size.saturating_sub(1))
            };
            if start > end {
                return Some(Err(()));
            }
            Some(Ok((start, end)))
        }
    } else {
        Some(Err(()))
    }
}

fn hex16(bytes: &[u8; 16]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(32);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Run an engine call off the async runtime.
async fn blocking<T, F>(f: F) -> ApiResult<T>
where
    F: FnOnce() -> ApiResult<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| ApiError::engine_unusable())?
}

/// Take the engine lock.
fn engine_lock(
    engine: &Arc<Mutex<DaemonEngine>>,
) -> ApiResult<parking_lot::MutexGuard<'_, DaemonEngine>> {
    Ok(engine.lock())
}

#[derive(Debug, Deserialize)]
pub struct ReplicationQuery {
    #[serde(default)]
    pub from_lsn: u64,
    pub limit: Option<usize>,
}

pub async fn replication_records(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ReplicationQuery>,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let engine = state.engine();
    let limit = query.limit.unwrap_or(100).min(500);
    let from_lsn = query.from_lsn;

    let (records, highest_lsn) = blocking(move || {
        let guard = engine_lock(&engine)?;
        let records = guard.read_records_from(from_lsn, limit)?;
        let highest = guard.next_lsn().saturating_sub(1);
        Ok((records, highest))
    })
    .await?;

    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine as _;

    let mut dtos = Vec::with_capacity(records.len());
    for (lsn, record) in records {
        let kind = record.kind();
        let payload = record.encode().map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "encode_error",
                e.to_string(),
            )
        })?;
        dtos.push(crate::replication::ReplicatedRecordDto {
            lsn,
            kind,
            payload_base64: BASE64.encode(&payload),
        });
    }

    let has_more = dtos.len() >= limit;
    Ok(Json(crate::replication::ReplicationResponse {
        records: dtos,
        highest_lsn,
        has_more,
    })
    .into_response())
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SyncCommitPayload {
    pub lsn: u64,
    pub kind: u8,
    pub payload: Vec<u8>,
}

pub async fn receive_sync_commit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<SyncCommitPayload>,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let engine = state.engine();
    blocking(move || {
        let mut guard = engine_lock(&engine)?;
        let record = Record::decode(payload.kind, &payload.payload, payload.lsn)?
            .ok_or_else(|| ApiError::bad_request("unknown record kind in sync commit"))?;
        guard.apply_replicated_record(payload.lsn, &record)?;
        Ok(())
    })
    .await?;

    Ok(StatusCode::NO_CONTENT.into_response())
}

pub async fn push_sync_replication(state: &AppState, target_lsn: u64) -> ApiResult<()> {
    let Some(follow_cfg) = &state.config().sync_follower else {
        return Ok(());
    };

    let client = crate::replication::create_replication_client(follow_cfg).map_err(|e| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "sync_replication_error",
            e.to_string(),
        )
    })?;

    // 1. Query follower's current next_lsn via /v1/health
    let health_url = format!("{}/v1/health", follow_cfg.primary_url.trim_end_matches('/'));
    let mut health_req = client.get(&health_url);
    if let Some(token) = &follow_cfg.token {
        health_req = health_req.header("Authorization", format!("Bearer {token}"));
    }
    let follower_next_lsn = match health_req.send().await {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(v) = resp.json::<serde_json::Value>().await {
                v.get("next_lsn").and_then(|n| n.as_u64()).unwrap_or(0)
            } else {
                0
            }
        }
        Ok(resp) => {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "sync_replication_error",
                format!("follower health check failed with HTTP {}", resp.status()),
            ));
        }
        Err(e) => {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "sync_replication_timeout",
                format!("follower unreachable: {e}"),
            ));
        }
    };

    if follower_next_lsn > target_lsn {
        return Ok(());
    }

    let records_count = (target_lsn - follower_next_lsn + 1) as usize;
    let engine = state.engine();
    let records_to_replicate = blocking(move || {
        let guard = engine_lock(&engine)?;
        let records = guard.read_records_from(follower_next_lsn, records_count)?;

        let mut items = Vec::new();
        for (lsn, record) in records {
            let mut chunks = Vec::new();
            if let Record::ObjectCommit(commit) = &record {
                if let JournalBody::Chunked(ch) = &commit.body {
                    for c in ch {
                        let mut data = Vec::new();
                        if let Ok(Some(_)) = guard.read_blob(&c.hash, &mut data) {
                            chunks.push((c.hash, data));
                        }
                    }
                }
            }
            items.push((lsn, record, chunks));
        }
        Ok(items)
    })
    .await?;

    // 2. For each missing record, push referenced chunks then replicated record
    for (rec_lsn, record, chunks) in records_to_replicate {
        // Push any referenced chunk blobs first
        for (hash, data) in chunks {
            let blob_url = format!(
                "{}/v1/blobs/{}",
                follow_cfg.primary_url.trim_end_matches('/'),
                hash.to_hex()
            );
            let mut req = client.put(&blob_url).body(data);
            if let Some(token) = &follow_cfg.token {
                req = req.header("Authorization", format!("Bearer {token}"));
            }
            let resp = req.send().await.map_err(|e| {
                ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "sync_replication_timeout",
                    e.to_string(),
                )
            })?;
            if !resp.status().is_success() {
                return Err(ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "sync_replication_error",
                    format!("follower rejected blob: {}", resp.status()),
                ));
            }
        }

        // Push synchronous commit record
        let kind = record.kind();
        let payload = record
            .encode()
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        let commit_url = format!(
            "{}/v1/replication/sync-commit",
            follow_cfg.primary_url.trim_end_matches('/')
        );
        let mut req = client.post(&commit_url).json(&SyncCommitPayload {
            lsn: rec_lsn,
            kind,
            payload,
        });
        if let Some(token) = &follow_cfg.token {
            req = req.header("Authorization", format!("Bearer {token}"));
        }

        let resp = req.send().await.map_err(|e| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "sync_replication_timeout",
                e.to_string(),
            )
        })?;

        if !resp.status().is_success() {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "sync_replication_error",
                format!("follower rejected sync commit: {}", resp.status()),
            ));
        }
    }

    Ok(())
}

pub async fn get_blob(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(hash_str): Path<String>,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let hash = lg_core::hash::Blake3::from_hex(&hash_str)
        .ok_or_else(|| ApiError::bad_request("invalid blob hex hash"))?;
    let engine = state.engine();

    let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(CHANNEL_DEPTH);
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);

    tokio::task::spawn_blocking(move || {
        let guard = engine.lock();
        let mut writer = ChannelWriter { tx };
        if let Err(e) = guard.read_blob(&hash, &mut writer) {
            let _ = writer
                .tx
                .blocking_send(Err(io::Error::other(e.to_string())));
        }
    });

    let mut response = Body::from_stream(stream).into_response();
    set_header(
        response.headers_mut(),
        "content-type",
        "application/octet-stream".to_string(),
    );
    Ok(response)
}

pub async fn put_blob(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(hash_str): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let hash = lg_core::hash::Blake3::from_hex(&hash_str)
        .ok_or_else(|| ApiError::bad_request("invalid blob hex hash"))?;
    let engine = state.engine();

    blocking(move || {
        let mut guard = engine_lock(&engine)?;
        guard.repair_blob(&hash, &body)?;
        Ok(())
    })
    .await?;

    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Debug, Deserialize, Default)]
pub struct CompactRequest {
    pub older_than_ms: Option<u64>,
    pub retention_floor_lsn: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct CompactResponse {
    pub segments_examined: usize,
    pub segments_compacted: usize,
    pub records_copied: u64,
    pub bytes_reclaimed: u64,
}

pub async fn compact(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<Option<CompactRequest>>,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    check_writable(&state)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let older_than_ms = req
        .as_ref()
        .and_then(|r| r.older_than_ms)
        .unwrap_or(86_400_000);
    let retention_floor = req.as_ref().and_then(|r| r.retention_floor_lsn);

    let engine = state.engine();
    let stats = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        let floor = retention_floor.or_else(|| guard.index().checkpoint_lsn().unwrap_or(None));
        Ok(guard.compact_with_retention(older_than_ms, floor)?)
    })
    .await?;

    Ok(Json(CompactResponse {
        segments_examined: stats.segments_examined,
        segments_compacted: stats.segments_compacted,
        records_copied: stats.records_copied,
        bytes_reclaimed: stats.bytes_reclaimed,
    })
    .into_response())
}

#[derive(Debug, Serialize)]
pub struct PromoteResponse {
    pub node_id: String,
    pub role: String,
    pub promoted_at_lsn: u64,
}

pub async fn promote(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let engine = state.engine();
    let (node_id, next_lsn) = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        let next_lsn = guard.next_lsn();
        guard.set_config("replication.role", "primary")?;
        guard.set_config("replication.promoted_at_lsn", &next_lsn.to_string())?;
        guard.set_config("replication.follow_url", "")?;
        Ok((guard.node_id().to_string(), next_lsn))
    })
    .await?;

    Ok(Json(PromoteResponse {
        node_id,
        role: "primary".to_string(),
        promoted_at_lsn: next_lsn,
    })
    .into_response())
}

#[derive(Debug, Deserialize, Default)]
pub struct PackRequest {
    pub max_blob_size: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct PackApiResponse {
    pub blobs_packed: usize,
    pub bytes_packed: u64,
    pub packs_created: usize,
}

pub async fn pack_blobs(
    State(state): State<AppState>,
    headers: HeaderMap,
    req: Option<Json<PackRequest>>,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    check_writable(&state)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let max_size = req
        .as_ref()
        .and_then(|Json(r)| r.max_blob_size)
        .unwrap_or(256 * 1024); // 256 KiB default

    let engine = state.engine();
    let stats = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        Ok(guard.pack_small_blobs(max_size)?)
    })
    .await?;

    Ok(Json(PackApiResponse {
        blobs_packed: stats.blobs_packed,
        bytes_packed: stats.bytes_packed,
        packs_created: stats.packs_created,
    })
    .into_response())
}

#[derive(Debug, Deserialize)]
pub struct CreateDropTokenRequest {
    pub label: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default = "default_drop_expires")]
    pub expires_in_secs: u64,
    pub max_bytes: Option<u64>,
}

fn default_drop_expires() -> u64 {
    86400 // 24 hours
}

fn decode_url_component(input: &str) -> String {
    let mut bytes = Vec::with_capacity(input.len());
    let mut chars = input.bytes();
    while let Some(b) = chars.next() {
        if b == b'%' {
            if let (Some(h1), Some(h2)) = (chars.next(), chars.next()) {
                if let Ok(hex) =
                    u8::from_str_radix(std::str::from_utf8(&[h1, h2]).unwrap_or(""), 16)
                {
                    bytes.push(hex);
                    continue;
                }
            }
        } else if b == b'+' {
            bytes.push(b' ');
        } else {
            bytes.push(b);
        }
    }
    String::from_utf8(bytes).unwrap_or_else(|_| input.to_string())
}

/// GET /drop/{token_id} - Serves the web upload page for mobile and desktop.
pub async fn drop_page(State(state): State<AppState>, Path(token_id): Path<String>) -> Response {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let token_opt = state.tokens().read().get_drop_token(&token_id).cloned();
    let Some(token) = token_opt else {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            "<h1>404 Not Found</h1><p>The requested Magic Drop link does not exist or has been revoked.</p>",
        ).into_response();
    };

    if token.is_expired(now) {
        return (
            StatusCode::GONE,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            "<h1>410 Link Expired</h1><p>This Magic Drop link has expired.</p>",
        )
            .into_response();
    }

    let total_str = match token.max_bytes {
        Some(b) => format!("{:.1} GB", b as f64 / 1_000_000_000.0),
        None => "Unlimited".to_string(),
    };
    let remaining_str = match token.max_bytes {
        Some(max) => {
            let left = max.saturating_sub(token.bytes_uploaded);
            if left >= 1_000_000_000 {
                format!("{:.1} GB", left as f64 / 1_000_000_000.0)
            } else {
                format!("{:.1} MB", left as f64 / 1_000_000.0)
            }
        }
        None => "Unlimited".to_string(),
    };
    let html = crate::drop_ui::render_drop_page(&token, &total_str, &remaining_str);
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
}

/// POST /drop/{token_id}/upload - Streams incoming file directly to engine.
pub async fn drop_upload(
    State(state): State<AppState>,
    Path(token_id): Path<String>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    check_writable(&state)?;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let token = {
        let guard = state.tokens().read();
        let Some(t) = guard.get_drop_token(&token_id) else {
            return Err(ApiError::not_found("drop token not found"));
        };
        if t.is_expired(now) {
            return Err(ApiError::bad_request("magic drop link has expired"));
        }
        if !t.has_quota(0) {
            return Err(ApiError::payload_too_large(
                "magic drop upload quota exceeded",
            ));
        }
        t.clone()
    };

    let name_from_query = uri.query().and_then(|q| {
        q.split('&').find_map(|pair| {
            let mut parts = pair.splitn(2, '=');
            if parts.next()? == "name" {
                let v = parts.next()?;
                Some(decode_url_component(v))
            } else {
                None
            }
        })
    });

    let raw_name = headers
        .get("x-lg-file-name")
        .and_then(|v| v.to_str().ok())
        .map(decode_url_component)
        .or(name_from_query)
        .unwrap_or_else(|| "drop.dat".to_string());

    let clean_name = raw_name.trim().trim_start_matches('/').replace('\\', "/");
    let full_name = if token.prefix.is_empty() {
        clean_name
    } else {
        format!("{}/{}", token.prefix.trim_end_matches('/'), clean_name)
    };
    validate_name(&full_name)?;

    let upfront_len = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if let Some(len) = upfront_len {
        let reserve_res = {
            let mut tokens = state.tokens().write();
            tokens.try_reserve_quota(&token_id, len)
        };
        if let Err(reason) = reserve_res {
            return Err(ApiError::payload_too_large(reason));
        }
    }

    let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(CHANNEL_DEPTH);
    let engine = state.engine();
    let task_name = full_name.clone();

    let commit = tokio::task::spawn_blocking(move || -> Result<Committed, ApiError> {
        let mut guard = engine_lock(&engine)?;
        let reader = ChannelReader::new(rx);
        let committed = guard.put(&task_name, reader)?;
        Ok(committed)
    });

    let mut body = body;
    let mut streamed_bytes = 0u64;
    let mut quota_exceeded = false;

    while let Some(frame) = body.frame().await {
        match frame {
            Ok(frame) => {
                if let Ok(data) = frame.into_data() {
                    let chunk_len = data.len() as u64;
                    streamed_bytes = streamed_bytes.saturating_add(chunk_len);

                    if upfront_len.is_none() {
                        let reserve_res = {
                            let mut tokens = state.tokens().write();
                            tokens.try_reserve_quota(&token_id, chunk_len)
                        };
                        if let Err(reason) = reserve_res {
                            quota_exceeded = true;
                            let _ = tx
                                .send(Err(io::Error::new(io::ErrorKind::PermissionDenied, reason)))
                                .await;
                            break;
                        }
                    } else if !token.has_quota(streamed_bytes) {
                        quota_exceeded = true;
                        let _ = tx
                            .send(Err(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                "magic drop upload quota exceeded",
                            )))
                            .await;
                        break;
                    }
                    if tx.send(Ok(data)).await.is_err() {
                        break;
                    }
                }
            }
            Err(e) => {
                let _ = tx.send(Err(io::Error::other(e.to_string()))).await;
                break;
            }
        }
    }
    drop(tx);

    let commit_res = commit.await.map_err(|_| ApiError::engine_unusable());
    if quota_exceeded {
        {
            let mut tokens = state.tokens().write();
            if let Some(len) = upfront_len {
                tokens.release_quota(&token_id, len);
            } else {
                tokens.release_quota(&token_id, streamed_bytes);
            }
        }
        return Err(ApiError::payload_too_large(
            "magic drop upload quota exceeded",
        ));
    }

    let committed = match commit_res? {
        Ok(c) => c,
        Err(e) => {
            {
                let mut tokens = state.tokens().write();
                if let Some(len) = upfront_len {
                    tokens.release_quota(&token_id, len);
                } else {
                    tokens.release_quota(&token_id, streamed_bytes);
                }
            }
            return Err(e);
        }
    };

    state.metrics().requests.fetch_add(1, RELAXED);

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "success": true,
            "name": full_name,
            "size": committed.size,
            "version": committed.version,
            "content_hash": committed.content_hash.to_hex(),
        })),
    )
        .into_response())
}

/// POST /v1/drop-tokens - Mint a new drop token (Authenticated).
pub async fn create_drop_token(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateDropTokenRequest>,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    check_writable(&state)?;

    let engine = state.engine();
    let label = req.label;
    let prefix = req.prefix;
    let expires = req.expires_in_secs;
    let max_bytes = req.max_bytes;

    let token = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        crate::auth::mint_drop_token(&mut *guard, &label, &prefix, expires, max_bytes)
            .map_err(ApiError::from)
    })
    .await?;

    state.tokens().write().add_drop_token(token.clone());
    state.metrics().requests.fetch_add(1, RELAXED);

    Ok((StatusCode::CREATED, Json(token)).into_response())
}

/// GET /v1/drop-tokens - List all drop tokens (Authenticated).
pub async fn list_drop_tokens(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    authorize(&state, &headers)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let tokens = state.tokens().read().list_drop_tokens().to_vec();
    Ok(Json(tokens).into_response())
}
