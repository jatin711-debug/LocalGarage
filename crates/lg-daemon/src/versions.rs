//! Overwritten versions: listing them, making one current again, and removing
//! them early.
//!
//! Replacing a file keeps what it replaced for 30 days, as deleting one does.
//! Old versions never stand in the way of an upload: an account with a quota
//! keeps as many as fit beside its current files, and the longest replaced
//! ones go first when something new needs the room.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use lg_core::engine::OLD_VERSION_RETENTION;
use lg_core::index::ObjectVersion;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api_error::{ApiError, ApiResult};
use crate::routes::{
    account_quota, authenticate_mutating, authenticate_scoped, blocking, check_backup_idle,
    check_upload_budget, check_writable, engine_lock, fit_old_versions, object_write_budget,
    push_sync_replication, scoped_name, scoped_prefix, visible_name, ObjectResponse,
};
use crate::AppState;

#[derive(Debug, Deserialize)]
pub struct ListVersionsQuery {
    pub name: String,
    /// `next_before` of the page before.
    pub before: Option<u64>,
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreVersionRequest {
    pub name: String,
    pub version: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PurgeVersionsRequest {
    pub name: String,
    /// Without it, every old version of the name is removed.
    pub version: Option<u64>,
}

fn version_json(version: &ObjectVersion, superseded_at: Option<u64>) -> Value {
    json!({
        "version": version.version,
        "size": version.size,
        "content_hash": version.content_hash.to_hex(),
        "created_at_unix_ms": version.created_at_unix_ms,
        "current": superseded_at.is_none(),
        "superseded_at_unix_ms": superseded_at,
        "expires_at_unix_ms": superseded_at
            .map(|at| at.saturating_add(OLD_VERSION_RETENTION.as_millis() as u64)),
    })
}

/// `GET /v1/versions?name=`: the current version, then the ones it replaced,
/// newest first. `GET /v1/objects/{name}?version=` downloads any of them.
pub async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListVersionsQuery>,
) -> ApiResult<Response> {
    let principal = authenticate_scoped(&state, &headers, "objects:read")?;
    let name = scoped_name(&principal, &query.name)?;
    let limit = query.limit.unwrap_or(100).clamp(1, 1000);
    let reader = state.reader();
    let (versions, next_before) = blocking(move || {
        let head = reader
            .head(&name)?
            .ok_or_else(|| ApiError::not_found("no live object by that name"))?;
        let old = reader.old_versions(&name, query.before, limit)?;
        let next_before = (old.len() == limit)
            .then(|| old.last().map(|old| old.version.version))
            .flatten();
        let mut versions = Vec::with_capacity(old.len() + 1);
        if query.before.is_none() {
            versions.push(version_json(&head, None));
        }
        versions.extend(
            old.iter()
                .map(|old| version_json(&old.version, Some(old.superseded_at_unix_ms))),
        );
        Ok((versions, next_before))
    })
    .await?;
    Ok(Json(json!({
        "name": query.name,
        "versions": versions,
        "next_before": next_before,
    }))
    .into_response())
}

/// `POST /v1/versions/restore`: commit an old version's content as the new
/// current version. The one it replaces becomes an old version in turn.
pub async fn restore(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<RestoreVersionRequest>,
) -> ApiResult<Response> {
    let principal = authenticate_mutating(&state, &headers)?;
    check_writable(&state)?;
    let name = scoped_name(&principal, &request.name)?;
    let not_found = || ApiError::not_found("no such older version");

    // Read it in full first: making a damaged version current would hide the
    // good one. The engine stays free meanwhile, so this may take its time.
    let reader = state.reader();
    let task_name = name.clone();
    blocking(move || {
        let plan = reader
            .read_plan_of(&task_name, request.version)?
            .ok_or_else(not_found)?;
        reader
            .blob_reader()
            .stream_owned_chunks(&plan, |_| Ok(()))?;
        Ok(())
    })
    .await?;

    let committer = state.committer();
    let max_object_bytes = state.config().max_object_bytes;
    let task_principal = principal.clone();
    let committed = committer
        .run_async(move |engine| {
            let size = engine
                .index()
                .old_versions_of(&name, Some(request.version))?
                .first()
                .map(|old| old.version.size)
                .ok_or_else(not_found)?;
            let budget = object_write_budget(engine, &task_principal, &name, max_object_bytes)?;
            check_upload_budget(size, budget, max_object_bytes)?;
            let committed = engine
                .restore_version(&name, request.version)?
                .ok_or_else(not_found)?;
            let quota = account_quota(engine, &task_principal).unwrap_or_default();
            fit_old_versions(engine, quota);
            Ok(committed)
        })
        .await?;
    push_sync_replication(&state, committed.lsn).await?;
    state.notify_indexers();

    let mut response = ObjectResponse::from(committed);
    response.name = visible_name(&principal, &response.name);
    Ok((StatusCode::CREATED, Json(response)).into_response())
}

/// `POST /v1/versions/purge`: remove one old version of a name, or all of
/// them. The current version stays.
pub async fn purge(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<PurgeVersionsRequest>,
) -> ApiResult<Response> {
    let principal = authenticate_mutating(&state, &headers)?;
    check_writable(&state)?;
    check_backup_idle(&state)?;
    let name = scoped_name(&principal, &request.name)?;
    let engine = state.engine();
    let last_lsn = blocking(move || {
        engine_lock(&engine)?
            .purge_old_versions(&name, request.version)?
            .ok_or_else(|| ApiError::not_found("no such older version"))
    })
    .await?;
    push_sync_replication(&state, last_lsn).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `DELETE /v1/versions`: remove every old version the caller owns.
pub async fn purge_all(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    let principal = authenticate_mutating(&state, &headers)?;
    check_writable(&state)?;
    check_backup_idle(&state)?;
    let prefix = scoped_prefix(&principal, "")?;
    let engine = state.engine();
    let last_lsn = blocking(move || {
        let mut last = None;
        // Others get a turn at the engine between two batches.
        while let Some(lsn) = engine_lock(&engine)?.purge_all_old_versions(&prefix)? {
            last = Some(lsn);
        }
        Ok(last)
    })
    .await?;
    if let Some(lsn) = last_lsn {
        push_sync_replication(&state, lsn).await?;
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}
