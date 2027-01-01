//! Managing credentials while the node is running (administrators only).
//!
//! A change is durable before it is answered, and it is published to the
//! in-memory view while the engine is still held, so a revoked token stops
//! working before the request that revoked it returns.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::api_error::{ApiError, ApiResult};
use crate::auth::{self, TokenKind, TokenStore};
use crate::routes::{
    authenticate, blocking, check_writable, engine_lock, require_admin, require_admin_mutating,
};
use crate::AppState;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MintTokenRequest {
    pub label: String,
    /// The account the token acts for. Required for an `account` token, and
    /// refused for any other kind.
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub kind: TokenKind,
}

/// `GET /v1/admin/tokens`: every credential, without secrets.
pub async fn list(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    require_admin(authenticate(&state, &headers)?)?;
    let tokens = state.tokens().read().token_infos();
    Ok(Json(json!({ "tokens": tokens })).into_response())
}

/// `POST /v1/admin/tokens`: the secret is in this response and nowhere else.
pub async fn mint(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<MintTokenRequest>,
) -> ApiResult<Response> {
    let principal = require_admin_mutating(&state, &headers)?;
    check_writable(&state)?;
    let engine = state.engine();
    let tokens = state.tokens().clone();
    let (info, secret) = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        let minted = auth::mint_token(
            &mut guard,
            request.kind,
            &request.label,
            request.username.as_deref(),
            principal.account_id.as_deref(),
        )?;
        tokens
            .write()
            .replace_credentials(TokenStore::load(&guard)?);
        Ok(minted)
    })
    .await?;
    let mut body = serde_json::to_value(&info)
        .map_err(|error| ApiError::from(lg_core::Error::Encode(error.to_string())))?;
    body["token"] = json!(secret);
    Ok((StatusCode::CREATED, Json(body)).into_response())
}

/// `DELETE /v1/admin/tokens/{id}`: the token stops working at once.
pub async fn revoke(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let principal = require_admin_mutating(&state, &headers)?;
    check_writable(&state)?;
    let engine = state.engine();
    let tokens = state.tokens().clone();
    blocking(move || {
        let mut guard = engine_lock(&engine)?;
        auth::revoke_token(&mut guard, &id, principal.account_id.as_deref())?;
        tokens
            .write()
            .replace_credentials(TokenStore::load(&guard)?);
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `DELETE /v1/drop-tokens/{id}`: the link stops accepting files at once, also
/// for an upload that is under way. What was already stored stays.
pub async fn revoke_drop(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let principal = require_admin_mutating(&state, &headers)?;
    check_writable(&state)?;
    let engine = state.engine();
    let tokens = state.tokens().clone();
    blocking(move || {
        let mut guard = engine_lock(&engine)?;
        auth::revoke_drop_token(&mut guard, &id, principal.account_id.as_deref())?;
        tokens
            .write()
            .replace_credentials(TokenStore::load(&guard)?);
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
