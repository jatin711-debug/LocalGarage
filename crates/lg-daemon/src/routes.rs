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

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, OnceLock};

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use bytes::BytesMut;
use http_body_util::BodyExt;
use lg_core::engine::Committed;
use lg_core::index::ListCursor;
use lg_core::journal::{Body as JournalBody, Record};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::mpsc;

use crate::api_error::{ApiError, ApiResult};
use crate::auth::Principal;
use crate::body::{
    ChannelReader, UploadMessage, DOWNLOAD_CHANNEL_DEPTH, UPLOAD_CHANNEL_DEPTH,
    UPLOAD_COALESCE_BYTES,
};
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
    pub mime_type: String,
    pub lsn: u64,
    pub deduplicated: bool,
}

impl From<Committed> for ObjectResponse {
    fn from(c: Committed) -> Self {
        let mime_type = content_type_for_name(&c.name).to_string();
        ObjectResponse {
            object_id: hex16(&c.object_id.0),
            name: c.name,
            version: c.version,
            size: c.size,
            content_hash: c.content_hash.to_hex(),
            mime_type,
            lsn: c.lsn,
            deduplicated: c.deduplicated,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub prefix: String,
    /// `next_after` of the page before, with the same `sort`.
    pub after: Option<String>,
    /// `name`, the default, or `newest`.
    pub sort: Option<String>,
    pub limit: Option<usize>,
    pub kind: Option<String>,
    pub mime: Option<String>,
    pub q: Option<String>,
    pub mode: Option<String>,
    pub tag: Option<String>,
    /// Only photos this person, by id, is in.
    pub person: Option<String>,
    pub min_score: Option<f32>,
    pub from_unix_ms: Option<u64>,
    pub to_unix_ms: Option<u64>,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
}

const DASHBOARD_HTML: &str = include_str!("dashboard.html");
const WEB_INDEX_HTML: &str = include_str!("web-dist/index.html");
const WEB_APP_JS: &[u8] = include_bytes!("web-dist/app.js");
const WEB_APP_CSS: &[u8] = include_bytes!("web-dist/app.css");

fn static_etag(slot: &'static OnceLock<String>, bytes: &[u8]) -> &'static str {
    slot.get_or_init(|| format!("\"{}\"", lg_core::Blake3::of(bytes).to_hex()))
        .as_str()
}

fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    let Some(raw) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    raw.split(',').any(|candidate| {
        let candidate = candidate.trim();
        let candidate = candidate.strip_prefix("W/").unwrap_or(candidate);
        candidate == "*" || candidate == etag
    })
}

fn serve_static_asset(
    headers: &HeaderMap,
    content_type: &'static str,
    etag: &'static str,
    body: &'static [u8],
) -> Response {
    if if_none_match_matches(headers, etag) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, "private, no-cache, must-revalidate"),
            ],
        )
            .into_response();
    }
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, "private, no-cache, must-revalidate"),
        ],
        body,
    )
        .into_response()
}

pub async fn web_index(headers: HeaderMap) -> Response {
    static ETAG: OnceLock<String> = OnceLock::new();
    serve_static_asset(
        &headers,
        "text/html; charset=utf-8",
        static_etag(&ETAG, WEB_INDEX_HTML.as_bytes()),
        WEB_INDEX_HTML.as_bytes(),
    )
}

pub async fn web_app(headers: HeaderMap) -> Response {
    static ETAG: OnceLock<String> = OnceLock::new();
    serve_static_asset(
        &headers,
        "text/javascript; charset=utf-8",
        static_etag(&ETAG, WEB_APP_JS),
        WEB_APP_JS,
    )
}

pub async fn web_css(headers: HeaderMap) -> Response {
    static ETAG: OnceLock<String> = OnceLock::new();
    serve_static_asset(
        &headers,
        "text/css; charset=utf-8",
        static_etag(&ETAG, WEB_APP_CSS),
        WEB_APP_CSS,
    )
}

#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Serialize)]
pub struct LoginResponse {
    pub account_id: String,
    pub username: String,
    pub role: String,
    pub csrf_token: String,
    pub expires_at_unix_ms: u64,
    pub must_change_password: bool,
    pub quota_bytes: Option<u64>,
    /// Bytes of the account's current files.
    pub usage_bytes: u64,
    /// Bytes of versions those files replaced. They use what the quota has
    /// left and give way when new files need it.
    pub old_version_bytes: u64,
    pub node_capacity_bytes: Option<u64>,
    pub node_used_bytes: Option<u64>,
    pub node_available_bytes: Option<u64>,
    pub node_logical_usage_bytes: Option<u64>,
}

/// Concurrent Argon2 password checks. Each holds about 19 MiB while it runs.
const PASSWORD_CHECK_SLOTS: usize = 2;
static PASSWORD_CHECKS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(PASSWORD_CHECK_SLOTS);
/// How long a sign-in waits for a free check slot before being told to retry.
const PASSWORD_QUEUE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

async fn hash_password_off_lock(password: String) -> ApiResult<String> {
    if password.len() < 12 {
        return Err(
            lg_core::Error::InvalidInput("password must be at least 12 bytes".to_string()).into(),
        );
    }
    let permit = tokio::time::timeout(PASSWORD_QUEUE_TIMEOUT, PASSWORD_CHECKS.acquire())
        .await
        .map_err(|_| {
            ApiError::rate_limited(
                1,
                "too many password operations in progress; try again shortly",
            )
        })?
        .map_err(|_| ApiError::engine_unusable())?;
    let (hashed, _permit) = tokio::task::spawn_blocking(move || {
        (crate::auth::hash_password_for_storage(&password), permit)
    })
    .await
    .map_err(|_| ApiError::engine_unusable())?;
    Ok(hashed?)
}

fn session_cookie(
    config: &crate::DaemonConfig,
    value: &str,
    max_age: u64,
) -> ApiResult<header::HeaderValue> {
    let secure = if config.tls.is_some() || !config.allow_insecure_cookies {
        "; Secure"
    } else {
        ""
    };
    format!("lg_session={value}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Lax{secure}")
        .parse()
        .map_err(|_| ApiError::engine_unusable())
}

/// Establish a node-local browser session. The session secret is returned only
/// as an HttpOnly cookie; the CSRF token is returned in the JSON body so the
/// frontend can echo it on mutating requests.
pub async fn login(
    State(state): State<AppState>,
    Json(req): Json<LoginRequest>,
) -> ApiResult<Response> {
    let username = crate::auth::normalize_username(&req.username)
        .map_err(|_| ApiError::unauthorized("invalid username or password"))?;
    let check_budget = || match state.rate_limiter().allow_login(&username) {
        Some(retry_after) => {
            Metrics::incr(&state.metrics().auth_rate_limited, 1);
            Err(ApiError::rate_limited(
                retry_after,
                "too many login failures; try again later",
            ))
        }
        None => Ok(()),
    };
    check_budget()?;
    // Argon2 runs on the blocking pool, outside the token store lock, and at
    // most PASSWORD_CHECK_SLOTS at a time: each check is deliberately slow and
    // memory-hard, and must neither stall the async executor nor let a burst
    // of logins exhaust memory.
    let permit = tokio::time::timeout(PASSWORD_QUEUE_TIMEOUT, PASSWORD_CHECKS.acquire())
        .await
        .map_err(|_| ApiError::rate_limited(1, "too many sign-ins in progress; try again shortly"))?
        .map_err(|_| ApiError::engine_unusable())?;
    check_budget()?;
    let check = state.tokens().read().password_check(&username);
    let password = req.password;
    let verifying = check.clone();
    // A disconnected request cannot cancel a running Argon2 job. Keep the
    // permit with that job and through publication of the result.
    let (verified, permit) =
        tokio::task::spawn_blocking(move || (verifying.verify(&password), permit))
            .await
            .map_err(|_| ApiError::engine_unusable())?;
    let Some(principal) = verified else {
        state.rate_limiter().record_login_failure(&username);
        Metrics::incr(&state.metrics().auth_failures, 1);
        return Err(ApiError::unauthorized("invalid username or password"));
    };
    let (session, csrf, expires_at_unix_ms) = {
        let mut tokens = state.tokens().write();
        // The account may have been disabled or reset while Argon2 ran.
        if !tokens.password_check_is_current(&check) {
            state.rate_limiter().record_login_failure(&username);
            Metrics::incr(&state.metrics().auth_failures, 1);
            return Err(ApiError::unauthorized("invalid username or password"));
        }
        tokens.create_session(&principal).map_err(ApiError::from)?
    };
    state.rate_limiter().record_login_success(&username);
    drop(permit);
    Metrics::incr(&state.metrics().auth_successes, 1);
    let account_id = principal.account_id.clone();
    let storage = account_storage(&state, account_id.as_deref()).await?;
    let is_admin = principal.is_admin();

    let cookie = session_cookie(state.config(), &session, 12 * 60 * 60)?;
    let mut response = (
        StatusCode::OK,
        Json(LoginResponse {
            account_id: account_id.unwrap_or_default(),
            username: principal.username,
            role: principal.role,
            csrf_token: csrf,
            expires_at_unix_ms,
            must_change_password: principal.must_change_password,
            quota_bytes: storage.quota_bytes,
            usage_bytes: storage.usage_bytes,
            old_version_bytes: storage.old_version_bytes,
            node_capacity_bytes: is_admin.then_some(storage.node_capacity_bytes),
            node_used_bytes: is_admin.then_some(storage.node_used_bytes),
            node_available_bytes: is_admin.then_some(storage.node_available_bytes),
            node_logical_usage_bytes: is_admin.then_some(storage.node_logical_usage_bytes),
        }),
    )
        .into_response();
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    Ok(response)
}

pub async fn logout(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    state.revoke_session(headers.get(header::COOKIE).and_then(|v| v.to_str().ok()));
    let mut response = StatusCode::NO_CONTENT.into_response();
    response
        .headers_mut()
        .insert(header::SET_COOKIE, session_cookie(state.config(), "", 0)?);
    Ok(response)
}

pub async fn current_user(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let principal = authenticate_any(&state, &headers)?;
    let storage = account_storage(&state, principal.account_id.as_deref()).await?;
    let csrf_token = state
        .session(headers.get(header::COOKIE).and_then(|v| v.to_str().ok()))
        .map(|(_, csrf)| csrf);
    let node_capacity_bytes = principal.is_admin().then_some(storage.node_capacity_bytes);
    let node_used_bytes = principal.is_admin().then_some(storage.node_used_bytes);
    let node_available_bytes = principal.is_admin().then_some(storage.node_available_bytes);
    let node_logical_usage_bytes = principal
        .is_admin()
        .then_some(storage.node_logical_usage_bytes);
    Ok(Json(json!({
        "account_id": principal.account_id,
        "username": principal.username,
        "role": principal.role,
        "scopes": principal.scopes,
        "csrf_token": csrf_token,
        "must_change_password": principal.must_change_password,
        "quota_bytes": storage.quota_bytes,
        "usage_bytes": storage.usage_bytes,
        "old_version_bytes": storage.old_version_bytes,
        "node_capacity_bytes": node_capacity_bytes,
        "node_used_bytes": node_used_bytes,
        "node_available_bytes": node_available_bytes,
        "node_logical_usage_bytes": node_logical_usage_bytes,
    }))
    .into_response())
}

#[derive(Debug, Deserialize)]
pub struct CreateUserRequest {
    pub username: String,
    /// Optional trusted bootstrap secret. When omitted, the daemon generates
    /// a random one-time password and returns it exactly once.
    pub password: Option<String>,
    #[serde(default = "default_member_role")]
    pub role: String,
    pub quota_bytes: Option<u64>,
}

fn default_member_role() -> String {
    "member".to_string()
}

#[derive(Debug, Deserialize)]
pub struct AccountStateRequest {
    pub enabled: Option<bool>,
    /// `null` clears a quota; an omitted field leaves the existing quota.
    pub quota_bytes: Option<Option<u64>>,
    #[serde(default)]
    pub clear_quota: bool,
}

#[derive(Debug, Deserialize)]
pub struct ResetPasswordRequest {
    pub password: String,
}

fn require_scope(principal: Principal, scope: &str) -> ApiResult<Principal> {
    if principal.can(scope) {
        Ok(principal)
    } else {
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "scope_required",
            format!("the {scope} scope is required"),
        ))
    }
}

pub(crate) fn require_admin(principal: Principal) -> ApiResult<Principal> {
    if principal.is_admin() {
        Ok(principal)
    } else {
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "admin_required",
            "administrator scope is required",
        ))
    }
}

pub(crate) fn require_admin_mutating(
    state: &AppState,
    headers: &HeaderMap,
) -> ApiResult<Principal> {
    let principal = require_admin(authenticate_mutating(state, headers)?)?;
    if let Some(account_id) = principal.account_id.as_deref() {
        if let Some(retry_after) = state.rate_limiter().allow_mutation(account_id) {
            return Err(ApiError::rate_limited(
                retry_after,
                "administrator mutation rate limit exceeded",
            ));
        }
    }
    Ok(principal)
}

/// Fast pre-check against the in-memory account view. The authoritative check
/// is [`ensure_deactivation_allowed_durably`], under the engine.
fn ensure_account_deactivation_allowed(
    state: &AppState,
    principal: &Principal,
    username: &str,
) -> ApiResult<()> {
    let tokens = state.tokens().read();
    deactivation_allowed(tokens.accounts(), principal, username)
}

/// The last-admin rule against durable account state, called with the engine
/// held so concurrent deactivations are decided one after another.
fn ensure_deactivation_allowed_durably(
    engine: &DaemonEngine,
    principal: &Principal,
    username: &str,
) -> ApiResult<()> {
    let accounts: Vec<crate::auth::Account> = engine
        .config_prefix(crate::auth::ACCOUNT_PREFIX)?
        .into_iter()
        .filter_map(|(_, value)| serde_json::from_str(&value).ok())
        .collect();
    deactivation_allowed(&accounts, principal, username)
}

fn deactivation_allowed(
    accounts: &[crate::auth::Account],
    principal: &Principal,
    username: &str,
) -> ApiResult<()> {
    let normalized = crate::auth::normalize_username(username).map_err(ApiError::from)?;
    let Some(target) = accounts
        .iter()
        .find(|account| account.username == normalized)
    else {
        return Ok(());
    };
    if principal.account_id.as_deref() == Some(target.id.as_str()) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "self_account_disable_forbidden",
            "an administrator cannot disable its own account",
        ));
    }
    if target.enabled && target.role == "admin" {
        let enabled_admins = accounts
            .iter()
            .filter(|account| account.enabled && account.role == "admin")
            .count();
        if enabled_admins <= 1 {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "last_admin_disable_forbidden",
                "the last enabled administrator cannot be disabled",
            ));
        }
    }
    Ok(())
}

pub async fn list_users(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    let principal = require_admin(authenticate(&state, &headers)?)?;
    let _ = principal;
    let accounts = state.tokens().read().accounts().to_vec();
    let reader = state.reader();
    let response = blocking(move || {
        let mut response = Vec::with_capacity(accounts.len());
        for account in accounts {
            let prefix = format!("users/{}/", account.id);
            let usage_bytes = reader.logical_usage(&prefix)?;
            response.push(json!({
                "id": account.id,
                "username": account.username,
                "role": account.role,
                "enabled": account.enabled,
                "quota_bytes": account.quota_bytes,
                "usage_bytes": usage_bytes,
                "must_change_password": account.must_change_password,
            }));
        }
        Ok(response)
    })
    .await?;
    Ok(Json(response).into_response())
}

pub async fn create_user(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateUserRequest>,
) -> ApiResult<Response> {
    let principal = require_admin_mutating(&state, &headers)?;
    check_writable(&state)?;
    let username = crate::auth::normalize_username(&req.username).map_err(ApiError::from)?;
    if req.role != "admin" && req.role != "member" {
        return Err(lg_core::Error::InvalidInput(
            "account role must be admin or member".to_string(),
        )
        .into());
    }
    let temporary_password = match req.password {
        Some(password) => password,
        None => crate::auth::generate_temporary_password().map_err(ApiError::from)?,
    };
    let password_hash = hash_password_off_lock(temporary_password.clone()).await?;
    let engine = state.engine();
    let role = req.role;
    let quota_bytes = req.quota_bytes;
    let actor_account_id = principal.account_id.clone();
    let account = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        Ok(crate::auth::create_account_with_hash_with_actor(
            &mut guard,
            &username,
            password_hash,
            &role,
            quota_bytes,
            true,
            actor_account_id.as_deref(),
        )?)
    })
    .await?;
    state.tokens().write().add_account(account.clone());
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": account.id,
            "username": account.username,
            "role": account.role,
            "enabled": account.enabled,
            "quota_bytes": account.quota_bytes,
            "must_change_password": account.must_change_password,
            "temporary_password": temporary_password,
        })),
    )
        .into_response())
}

pub async fn set_user_state(
    State(state): State<AppState>,
    Path(username): Path<String>,
    headers: HeaderMap,
    Json(req): Json<AccountStateRequest>,
) -> ApiResult<Response> {
    let principal = require_admin_mutating(&state, &headers)?;
    if req.enabled == Some(false) {
        ensure_account_deactivation_allowed(&state, &principal, &username)?;
    }
    check_writable(&state)?;
    let engine = state.engine();
    let tokens = state.tokens().clone();
    let account = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        if req.enabled == Some(false) {
            ensure_deactivation_allowed_durably(&guard, &principal, &username)?;
        }
        let quota_bytes = if req.clear_quota {
            Some(None)
        } else {
            req.quota_bytes
        };
        let actor_account_id = principal.account_id.clone();
        let account = crate::auth::update_account_with_actor(
            &mut guard,
            &username,
            req.enabled,
            quota_bytes,
            actor_account_id.as_deref(),
        )?;
        // Publish while the engine is still held, so the in-memory view
        // changes in the same order as the durable records.
        let mut tokens = tokens.write();
        tokens.add_account(account.clone());
        if !account.enabled {
            tokens.revoke_account_sessions(&account.id);
            tokens.revoke_account_tokens(&account.id);
        }
        Ok(account)
    })
    .await?;
    let reader = state.reader();
    let prefix = format!("users/{}/", account.id);
    let usage_bytes = blocking(move || Ok(reader.logical_usage(&prefix)?)).await?;
    Ok(Json(json!({
        "id": account.id,
        "username": account.username,
        "role": account.role,
        "enabled": account.enabled,
        "quota_bytes": account.quota_bytes,
        "usage_bytes": usage_bytes,
        "must_change_password": account.must_change_password,
    }))
    .into_response())
}

/// Disable an account while retaining its journal history. Account deletion
/// is intentionally a tombstone operation so ownership remains reconstructable
/// on every index rebuild and replicated metadata cannot become orphaned.
pub async fn delete_user(
    State(state): State<AppState>,
    Path(username): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let principal = require_admin_mutating(&state, &headers)?;
    ensure_account_deactivation_allowed(&state, &principal, &username)?;
    check_writable(&state)?;
    let engine = state.engine();
    let tokens = state.tokens().clone();
    let account = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        ensure_deactivation_allowed_durably(&guard, &principal, &username)?;
        let account = crate::auth::delete_account_with_actor(
            &mut guard,
            &username,
            principal.account_id.as_deref(),
        )?;
        let mut tokens = tokens.write();
        tokens.revoke_account_sessions(&account.id);
        tokens.revoke_account_tokens(&account.id);
        tokens.add_account(account.clone());
        Ok(account)
    })
    .await?;
    Ok(Json(json!({
        "id": account.id,
        "username": account.username,
        "enabled": account.enabled,
    }))
    .into_response())
}

/// Set an account's password as an administrator. Unless administrators reset
/// their own, someone else now knows it, so the account must replace it at the
/// next sign-in.
pub async fn reset_user_password(
    State(state): State<AppState>,
    Path(username): Path<String>,
    headers: HeaderMap,
    Json(req): Json<ResetPasswordRequest>,
) -> ApiResult<Response> {
    let principal = require_admin_mutating(&state, &headers)?;
    check_writable(&state)?;
    let password_hash = hash_password_off_lock(req.password).await?;
    let own_account = principal.account_id.is_some()
        && crate::auth::normalize_username(&username).map_err(ApiError::from)?
            == principal.username;
    let engine = state.engine();
    let account = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        Ok(crate::auth::reset_account_password_hash_with_actor(
            &mut guard,
            &username,
            password_hash,
            !own_account,
            principal.account_id.as_deref(),
        )?)
    })
    .await?;
    let mut tokens = state.tokens().write();
    tokens.revoke_account_sessions(&account.id);
    tokens.revoke_account_tokens(&account.id);
    tokens.add_account(account.clone());
    Ok(Json(json!({
        "id": account.id,
        "username": account.username,
        "enabled": account.enabled,
        "must_change_password": account.must_change_password,
    }))
    .into_response())
}

pub async fn revoke_user_tokens(
    State(state): State<AppState>,
    Path(username): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let principal = require_admin_mutating(&state, &headers)?;
    check_writable(&state)?;
    let normalized = crate::auth::normalize_username(&username).map_err(ApiError::from)?;
    let account = state
        .tokens()
        .read()
        .account_by_username(&normalized)
        .cloned()
        .ok_or_else(|| ApiError::not_found("account not found"))?;
    let engine = state.engine();
    let account_id = account.id.clone();
    let actor = principal.account_id.clone();
    let revoked = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        Ok(crate::auth::revoke_user_tokens_with_actor(
            &mut guard,
            &account_id,
            actor.as_deref(),
        )?)
    })
    .await?;
    {
        let mut tokens = state.tokens().write();
        tokens.revoke_account_tokens(&account.id);
        tokens.revoke_account_sessions(&account.id);
    }
    Ok(Json(json!({
        "username": account.username,
        "revoked": revoked,
    }))
    .into_response())
}

#[derive(Debug, Deserialize)]
pub struct AuditQuery {
    pub after: Option<u64>,
    pub limit: Option<usize>,
}

pub async fn audit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AuditQuery>,
) -> ApiResult<Response> {
    let _principal = require_admin(authenticate(&state, &headers)?)?;
    let after = query.after;
    let limit = query.limit.unwrap_or(100).clamp(1, 200);
    let reader = state.reader();
    let events = blocking(move || {
        let index = reader.index_reader()?;
        Ok(index.security_events_after(after, limit)?)
    })
    .await?;
    Ok(Json(json!({
        "events": events.iter().map(|event| json!({
            "lsn": event.lsn,
            "event_id": event.event.event_id,
            "actor_account_id": event.event.actor_account_id,
            "target_account_id": event.event.target_account_id,
            "target_token_id": event.event.target_token_id,
            "action": event.event.action,
            "result": event.event.result,
            "created_at_unix_ms": event.event.created_at_unix_ms,
            "correlation_id": event.event.correlation_id,
            "detail": event.event.detail,
        })).collect::<Vec<_>>(),
        "next_after": events.last().map(|event| event.lsn),
    }))
    .into_response())
}

/// Complete the mandatory password change for a newly provisioned account.
/// This endpoint deliberately accepts only the authenticated browser session:
/// a bearer token cannot be used to turn a one-time onboarding secret into a
/// permanent credential without CSRF protection.
pub async fn reset_password(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ResetPasswordRequest>,
) -> ApiResult<Response> {
    let principal = authenticate_password_reset(&state, &headers)?;
    check_writable(&state)?;
    let account_id = principal
        .account_id
        .clone()
        .ok_or_else(|| ApiError::unauthorized("an account session is required"))?;
    if let Some(retry_after) = state.rate_limiter().allow_mutation(&account_id) {
        return Err(ApiError::rate_limited(
            retry_after,
            "password mutation rate limit exceeded",
        ));
    }
    let password_hash = hash_password_off_lock(req.password).await?;
    let engine = state.engine();
    let account = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        Ok(crate::auth::complete_password_reset_hash_with_actor(
            &mut guard,
            &account_id,
            password_hash,
            principal.account_id.as_deref(),
        )?)
    })
    .await?;
    {
        // Whoever else signed in with the temporary password is signed out;
        // only the session that replaced it stays.
        let current = headers
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok())
            .and_then(crate::parse_session_cookie);
        let mut tokens = state.tokens().write();
        tokens.revoke_account_tokens(&account.id);
        tokens.revoke_other_account_sessions(&account.id, current);
        tokens.add_account(account.clone());
    }
    let storage = account_storage(&state, Some(account.id.as_str())).await?;
    let is_admin = account.role.as_str() == "admin";
    let csrf_token = state
        .session(headers.get(header::COOKIE).and_then(|v| v.to_str().ok()))
        .map(|(_, csrf)| csrf);
    Ok(Json(json!({
        "account_id": account.id,
        "username": account.username,
        "role": account.role,
        "csrf_token": csrf_token,
        "must_change_password": account.must_change_password,
        "quota_bytes": storage.quota_bytes,
        "usage_bytes": storage.usage_bytes,
        "old_version_bytes": storage.old_version_bytes,
        "node_capacity_bytes": is_admin.then_some(storage.node_capacity_bytes),
        "node_used_bytes": is_admin.then_some(storage.node_used_bytes),
        "node_available_bytes": is_admin.then_some(storage.node_available_bytes),
        "node_logical_usage_bytes": is_admin.then_some(storage.node_logical_usage_bytes),
    }))
    .into_response())
}

pub async fn dashboard(headers: HeaderMap) -> Response {
    static ETAG: OnceLock<String> = OnceLock::new();
    serve_static_asset(
        &headers,
        "text/html; charset=utf-8",
        static_etag(&ETAG, DASHBOARD_HTML.as_bytes()),
        DASHBOARD_HTML.as_bytes(),
    )
}

pub async fn health(State(state): State<AppState>) -> ApiResult<Response> {
    state.metrics().requests.fetch_add(1, RELAXED);

    let reader = state.reader();
    // Two point queries on one leased connection. Health is polled by
    // synchronous replication and load balancers; it must not scan the catalog.
    let (next_lsn, sessions) = blocking(move || {
        let index = reader.index_reader()?;
        Ok((index.next_lsn()?, index.active_session_count()?))
    })
    .await?;

    let is_follower = state.is_replica();
    let role = state.role();
    let durability = if is_follower {
        "replicated-follower: replicating from primary"
    } else {
        "single-node: corruption is detected, not repairable. Add a second node for redundancy."
    };

    Ok(Json(json!({
        "status": "ok",
        "role": role,
        "primary_url": state.config().follow.as_ref().map(|f| &f.primary_url),
        "node_id": state.node_id_str(),
        "uptime_seconds": state.uptime_secs(),
        "next_lsn": next_lsn,
        "uploads_in_flight": sessions,
        "durability": durability,
    }))
    .into_response())
}

/// Prometheus counters. They cover the whole node, so only administrators may
/// read them.
pub async fn metrics(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    state.metrics().requests.fetch_add(1, RELAXED);
    require_admin(authenticate(&state, &headers)?)?;
    state.cache().sync_thumbnail_metrics();
    let body = state
        .metrics()
        .render(state.node_id_str(), state.uptime_secs());
    Ok(([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], body).into_response())
}

#[derive(Debug, Serialize)]
struct ListedObject {
    name: String,
    size: u64,
    version: u64,
    content_hash: String,
    mime_type: &'static str,
    created_at_unix_ms: u64,
    /// When a photo was taken, by the camera's own clock and without a time
    /// zone: `YYYY-MM-DDTHH:MM:SS`.
    #[serde(skip_serializing_if = "Option::is_none")]
    captured_at: Option<String>,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    score: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tags: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
struct ListObjectsResponse {
    names: Vec<String>,
    objects: Vec<ListedObject>,
    next_after: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    search_mode: Option<&'static str>,
    /// Some listed photo's date has not been read yet, so asking again shortly
    /// gives a better answer.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    dates_pending: bool,
}

/// Capture dates of the listed objects, and whether any is still to be read.
fn listed_dates<'a>(
    reader: &lg_core::EngineReader,
    active: bool,
    objects: impl Iterator<Item = &'a lg_core::index::ObjectVersion>,
) -> lg_core::Result<(HashMap<lg_core::Blake3, Option<String>>, bool)> {
    if !active {
        return Ok((HashMap::new(), false));
    }
    let hashes: Vec<_> = objects
        .filter(|object| crate::search::is_embeddable_image(&object.name))
        .map(|object| object.content_hash)
        .collect();
    let dates = reader.photo_dates(&hashes)?;
    let pending = hashes.iter().any(|hash| !dates.contains_key(hash));
    Ok((dates, pending))
}

/// Read `sort` and `after`. Newest first continues after a date and a name,
/// written as `<date>:<name>`: the name alone would lose its place if that file
/// were deleted or its date became known in between.
fn list_cursor(principal: &Principal, query: &ListQuery) -> ApiResult<ListCursor> {
    let after = query.after.as_deref();
    match query.sort.as_deref() {
        None | Some("name") => {
            let name = after.map(|name| scoped_name(principal, name)).transpose()?;
            Ok(ListCursor::Name(name))
        }
        Some("newest") => {
            let after = after.map(|after| {
                let (sort_at, name) = after
                    .split_once(':')
                    .and_then(|(sort_at, name)| Some((sort_at.parse().ok()?, name)))
                    .ok_or_else(|| ApiError::bad_request("after does not belong to this sort"))?;
                Ok::<_, ApiError>((sort_at, scoped_name(principal, name)?))
            });
            Ok(ListCursor::Newest(after.transpose()?))
        }
        Some(_) => Err(ApiError::bad_request("sort must be name or newest")),
    }
}

/// The `next_after` that [`list_cursor`] reads back.
fn next_after(principal: &Principal, cursor: ListCursor) -> Option<String> {
    match cursor {
        ListCursor::Name(name) => Some(visible_name(principal, &name?)),
        ListCursor::Newest(after) => {
            let (sort_at, name) = after?;
            Some(format!("{sort_at}:{}", visible_name(principal, &name)))
        }
    }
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

pub async fn list_objects(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> ApiResult<Response> {
    let principal = authenticate_scoped(&state, &headers, "objects:read")?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let limit = query.limit.unwrap_or(1000).clamp(1, 10_000);
    let internal_prefix = scoped_prefix(&principal, &query.prefix)?;
    let mut cursor = list_cursor(&principal, &query)?;
    let kind_filter = query.kind.clone();
    let mime_filter = query.mime.as_ref().map(|value| value.to_ascii_lowercase());
    let raw_q = query
        .q
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let search_filter = raw_q.as_ref().map(|value| value.to_lowercase());
    let tag_filter = query
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let person_filter = match query.person.as_deref().filter(|id| !id.is_empty()) {
        Some(id) => Some(crate::people::PersonFilter::new(&state, &principal, id).await?),
        None => None,
    };
    let min_score = query
        .min_score
        .unwrap_or_else(|| state.search().default_min_score())
        .clamp(-1.0, 1.0);
    let from_unix_ms = query.from_unix_ms;
    let to_unix_ms = query.to_unix_ms;
    let min_size = query.min_size;
    let max_size = query.max_size;

    let dates_active = state.photo_dates().is_active();
    let embedder_active = state.search().is_active();
    let requested_mode = crate::search::SearchMode::parse(query.mode.as_deref(), embedder_active);
    let wants_semantic = (raw_q.is_some()
        && matches!(
            requested_mode,
            crate::search::SearchMode::Hybrid | crate::search::SearchMode::Semantic
        ))
        || tag_filter.is_some();

    if wants_semantic && embedder_active {
        let mut effective_mode = requested_mode;
        let query_vec = if let Some(q_text) = raw_q.as_deref() {
            if matches!(
                effective_mode,
                crate::search::SearchMode::Hybrid | crate::search::SearchMode::Semantic
            ) {
                match state.search().embed_query(q_text).await {
                    Ok(vec) => Some(vec),
                    Err(err) => {
                        if effective_mode == crate::search::SearchMode::Semantic {
                            return Err(ApiError::new(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "embedder_unavailable",
                                err,
                            ));
                        }
                        tracing::debug!(error = %err, "embedder unreachable; falling back to lexical search");
                        effective_mode = crate::search::SearchMode::Lexical;
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let model = state.search().model().unwrap_or_default().to_string();
        let dim = state
            .search()
            .dim()
            .unwrap_or(crate::search::DEFAULT_EMBEDDER_DIM);
        let reader = state.reader();
        let (ranked, tags, (dates, dates_pending)) = blocking(move || {
            use crate::search::{dot_product, RankQuery, Ranking, SearchMode};
            const PAGE: usize = 2000;
            // The best results are ranked by score. The order matters only
            // when there is nothing to score, and then the first ones win.
            let scored = search_filter.is_some() && effective_mode != SearchMode::Lexical;
            let mut cursor = match cursor {
                ListCursor::Newest(_) if !scored => ListCursor::Newest(None),
                _ => ListCursor::Name(None),
            };
            let list = |cursor: &ListCursor| match &person_filter {
                Some(person) => person.list(&reader, &internal_prefix, cursor, PAGE),
                None => reader.list_page(&internal_prefix, cursor, PAGE),
            };
            let matches = |detail: &lg_core::index::ObjectVersion| {
                let created = detail.created_at_unix_ms;
                kind_filter
                    .as_deref()
                    .is_none_or(|expected| media_kind(&detail.name) == expected)
                    && mime_filter
                        .as_deref()
                        .is_none_or(|expected| content_type_for_name(&detail.name) == expected)
                    && from_unix_ms.is_none_or(|value| created >= value)
                    && to_unix_ms.is_none_or(|value| created <= value)
                    && min_size.is_none_or(|value| detail.size >= value)
                    && max_size.is_none_or(|value| detail.size <= value)
            };

            let mut page = list(&cursor)?;
            let mut scores = std::collections::HashMap::new();
            match &query_vec {
                // Few objects: look up their own vectors, so a small account's
                // searches do not slow down as the other accounts grow.
                Some(query) if page.len() < PAGE => {
                    let hashes: Vec<_> = page.iter().map(|d| d.version.content_hash).collect();
                    for (hash, vec) in reader.embeddings_for_hashes(&hashes, &model, dim)? {
                        scores.insert(hash, dot_product(query, &vec));
                    }
                }
                Some(query) => reader.for_each_embedding(&model, dim, |hash, vec| {
                    scores.insert(hash, dot_product(query, vec));
                })?,
                None => {}
            }
            let tagged = match &tag_filter {
                Some(tag) => Some(reader.hashes_with_tag(&model, tag)?),
                None => None,
            };
            let query = RankQuery {
                lexical_query_lower: search_filter.as_deref(),
                mode: effective_mode,
                min_score,
                scores,
                tagged,
            };
            let mut ranking = Ranking::new(query, limit);
            loop {
                let next = page
                    .last()
                    .filter(|_| page.len() == PAGE)
                    .map(|last| cursor.after(last));
                page.into_iter()
                    .map(|listed| listed.version)
                    .filter(&matches)
                    .for_each(|detail| ranking.offer(detail));
                match next {
                    Some(after) if !ranking.is_complete() => {
                        cursor = after;
                        page = list(&cursor)?;
                    }
                    _ => break,
                }
            }
            let ranked = ranking.finish();
            let hashes: Vec<_> = ranked.iter().map(|r| r.version.content_hash).collect();
            let tags = reader.tags_for_hashes(&hashes, &model)?;
            let dates = listed_dates(&reader, dates_active, ranked.iter().map(|r| &r.version))?;
            Ok((ranked, tags, dates))
        })
        .await?;

        let mut names = Vec::with_capacity(ranked.len());
        let mut objects = Vec::with_capacity(ranked.len());
        for item in ranked {
            let name = visible_name(&principal, &item.version.name);
            names.push(name.clone());
            objects.push(ListedObject {
                name,
                size: item.version.size,
                version: item.version.version,
                content_hash: item.version.content_hash.to_hex(),
                mime_type: content_type_for_name(&item.version.name),
                created_at_unix_ms: item.version.created_at_unix_ms,
                captured_at: dates.get(&item.version.content_hash).cloned().flatten(),
                kind: media_kind(&item.version.name),
                score: item.score,
                tags: tags
                    .get(&item.version.content_hash)
                    .filter(|tags| !tags.is_empty())
                    .cloned(),
            });
        }
        let search_mode_str = match effective_mode {
            crate::search::SearchMode::Hybrid => "hybrid",
            crate::search::SearchMode::Semantic => "semantic",
            crate::search::SearchMode::Lexical => "lexical",
        };
        return Ok(Json(ListObjectsResponse {
            names,
            objects,
            next_after: None,
            search_mode: Some(search_mode_str),
            dates_pending,
        })
        .into_response());
    }

    if requested_mode == crate::search::SearchMode::Semantic && !embedder_active {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "embedder_disabled",
            "semantic search requires starting the daemon with --embedder-url",
        ));
    }

    let reader = state.reader();
    // Members do not see the account folder in front of their names, so a
    // search must not match it either.
    let hidden_prefix = principal
        .owner_prefix()
        .map(|prefix| format!("{prefix}/"))
        .unwrap_or_default();
    let tag_model = embedder_active
        .then(|| state.search().model().map(str::to_string))
        .flatten();
    let (details, next_internal, tags_map, (dates, dates_pending)) = blocking(move || {
        let mut details = Vec::with_capacity(limit.min(1024));
        let mut next_internal = None;
        // Over-fetch only when filters may reject rows; an unfiltered page is
        // exactly one indexed seek of `limit` rows.
        let filtered = kind_filter.is_some()
            || mime_filter.is_some()
            || search_filter.is_some()
            || from_unix_ms.is_some()
            || to_unix_ms.is_some()
            || min_size.is_some()
            || max_size.is_some();
        let fetch_limit = if filtered {
            limit.saturating_mul(4).clamp(limit, 10_000)
        } else {
            limit
        };
        loop {
            let batch = match &person_filter {
                Some(person) => person.list(&reader, &internal_prefix, &cursor, fetch_limit)?,
                None => reader.list_page(&internal_prefix, &cursor, fetch_limit)?,
            };
            let Some(last) = batch.last() else {
                break;
            };
            let batch_len = batch.len();
            cursor = cursor.after(last);
            let mut last_returned = None;
            for listed in batch {
                let detail = &listed.version;
                let kind_matches = kind_filter
                    .as_deref()
                    .map(|expected| media_kind(&detail.name) == expected)
                    .unwrap_or(true);
                let search_matches = search_filter
                    .as_deref()
                    .map(|expected| {
                        let name = &detail.name;
                        let visible = name.strip_prefix(&hidden_prefix).unwrap_or(name);
                        contains_ignore_ascii_case(visible, expected)
                    })
                    .unwrap_or(true);
                let mime_matches = mime_filter
                    .as_deref()
                    .map(|expected| content_type_for_name(&detail.name) == expected)
                    .unwrap_or(true);
                let date_matches = from_unix_ms
                    .map(|value| detail.created_at_unix_ms >= value)
                    .unwrap_or(true)
                    && to_unix_ms
                        .map(|value| detail.created_at_unix_ms <= value)
                        .unwrap_or(true);
                let size_matches = min_size.map(|value| detail.size >= value).unwrap_or(true)
                    && max_size.map(|value| detail.size <= value).unwrap_or(true);
                if kind_matches && mime_matches && search_matches && date_matches && size_matches {
                    last_returned = Some(cursor.after(&listed));
                    details.push(listed.version);
                    if details.len() == limit {
                        break;
                    }
                }
            }
            if details.len() == limit {
                next_internal = last_returned;
                break;
            }
            if batch_len < fetch_limit {
                break;
            }
        }
        let tags_map = if let Some(model) = tag_model {
            let mut hashes: Vec<lg_core::Blake3> = details.iter().map(|d| d.content_hash).collect();
            hashes.sort_unstable();
            hashes.dedup();
            reader.tags_for_hashes(&hashes, &model)?
        } else {
            std::collections::HashMap::new()
        };
        let dates = listed_dates(&reader, dates_active, details.iter())?;
        Ok((details, next_internal, tags_map, dates))
    })
    .await?;

    let mut names = Vec::with_capacity(details.len());
    let mut objects = Vec::with_capacity(details.len());
    for d in &details {
        let name = visible_name(&principal, &d.name);
        names.push(name.clone());
        let tags = tags_map
            .get(&d.content_hash)
            .filter(|v| !v.is_empty())
            .cloned();
        objects.push(ListedObject {
            name,
            size: d.size,
            version: d.version,
            content_hash: d.content_hash.to_hex(),
            mime_type: content_type_for_name(&d.name),
            created_at_unix_ms: d.created_at_unix_ms,
            captured_at: dates.get(&d.content_hash).cloned().flatten(),
            kind: media_kind(&d.name),
            score: None,
            tags,
        });
    }

    let next_after = next_internal.and_then(|cursor| next_after(&principal, cursor));

    Ok(Json(ListObjectsResponse {
        names,
        objects,
        next_after,
        search_mode: None,
        dates_pending,
    })
    .into_response())
}

/// GET /v1/search/status — derived semantic search configuration and indexing
/// progress. Admins see the whole node, everyone else only their own files.
pub async fn search_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let principal = authenticate_scoped(&state, &headers, "objects:read")?;
    state.metrics().requests.fetch_add(1, RELAXED);
    let owner = principal
        .owner_prefix()
        .filter(|_| !principal.is_admin())
        .map(|prefix| format!("{prefix}/"));
    let search = state.search().clone();
    let reader = state.reader();
    let status = tokio::task::spawn_blocking(move || search.status(&reader, owner.as_deref()))
        .await
        .map_err(|_| ApiError::engine_unusable())?;
    Ok(Json(status).into_response())
}

#[derive(Debug, Default, Deserialize)]
pub struct ReindexRequest {
    #[serde(default)]
    pub clear: bool,
    pub sync_batch: Option<usize>,
}

/// POST /v1/search/reindex — admin-only trigger to re-index derived semantic vectors.
pub async fn search_reindex(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<ReindexRequest>>,
) -> ApiResult<Response> {
    require_admin_mutating(&state, &headers)?;
    state.metrics().requests.fetch_add(1, RELAXED);
    if !state.search().is_active() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "embedder_disabled",
            if state.search().encrypted_blocked() {
                "semantic indexing is blocked on encrypted vaults unless --embedder-allow-encrypted is set"
            } else {
                "semantic search requires starting the daemon with --embedder-url"
            },
        ));
    }

    let req = body.map(|Json(v)| v).unwrap_or_default();
    let mut cleared = 0u64;
    if req.clear {
        let model = state.search().model().map(str::to_string);
        let engine = state.engine();
        cleared = blocking(move || {
            let mut guard = engine_lock(&engine)?;
            Ok(guard.clear_embeddings(model.as_deref())?)
        })
        .await?;
    }

    let mut indexed_now = 0usize;
    if let Some(batch) = req.sync_batch {
        let count = batch.clamp(1, 256);
        indexed_now = state
            .search()
            .index_pending_batch(&state, count, None)
            .await
            .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, "embedder_error", e))?
            .done;
    }
    state.search().notify_work();

    let search = state.search().clone();
    let reader = state.reader();
    let status = tokio::task::spawn_blocking(move || search.status(&reader, None))
        .await
        .map_err(|_| ApiError::engine_unusable())?;

    Ok(Json(json!({
        "cleared": cleared,
        "indexed_now": indexed_now,
        "status": status,
    }))
    .into_response())
}

pub(crate) fn require_faces_active(state: &AppState) -> ApiResult<String> {
    state.faces().model().map(str::to_string).ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "faces_disabled",
            if state.faces().encrypted_blocked() {
                "face scanning is blocked on encrypted vaults unless --faces-allow-encrypted is set"
            } else {
                "face scanning requires starting the daemon with --faces-url"
            },
        )
    })
}

/// GET /v1/faces/status — admin-only, because the counts cover every account.
pub async fn faces_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    require_admin(authenticate(&state, &headers)?)?;
    state.metrics().requests.fetch_add(1, RELAXED);
    let status = blocking(move || Ok(state.faces().status(&state.reader()))).await?;
    Ok(Json(status).into_response())
}

/// POST /v1/faces/rescan — admin-only. Wakes the scanner, optionally after
/// forgetting all face data (`clear`) or scanning a batch inline (`sync_batch`).
pub async fn faces_rescan(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<ReindexRequest>>,
) -> ApiResult<Response> {
    require_admin_mutating(&state, &headers)?;
    state.metrics().requests.fetch_add(1, RELAXED);
    let model = require_faces_active(&state)?;
    let req = body.map(|Json(v)| v).unwrap_or_default();
    let mut cleared = 0;
    if req.clear {
        let state = state.clone();
        cleared = blocking(move || {
            let _guard = state.faces().matching().lock();
            let engine = state.engine();
            let cleared = engine_lock(&engine)?.clear_faces(&model)?;
            Ok(cleared)
        })
        .await?;
    }
    let mut scanned_now = 0;
    if let Some(batch) = req.sync_batch {
        scanned_now = state
            .faces()
            .scan_pending_batch(&state, batch.clamp(1, 256), None)
            .await
            .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, "face_server_error", e))?
            .done;
    }
    state.faces().notify_work();
    let status = blocking(move || Ok(state.faces().status(&state.reader()))).await?;
    Ok(Json(json!({
        "cleared": cleared,
        "scanned_now": scanned_now,
        "status": status,
    }))
    .into_response())
}

/// GET /v1/faces/objects/{name} — face boxes in one of the caller's photos.
///
/// Boxes are fractions of the upright image. `person` is who the caller's
/// account says it is, or null. Recognition vectors are biometric and are
/// never returned.
pub async fn object_faces(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let principal = authenticate_scoped(&state, &headers, "objects:read")?;
    state.metrics().requests.fetch_add(1, RELAXED);
    let model = require_faces_active(&state)?;
    let internal_name = scoped_name(&principal, &name)?;
    let Some(head) = head_of(&state, &internal_name).await? else {
        return Err(ApiError::not_found(format!("no live object named {name}")));
    };
    let reader = state.reader();
    let account = principal.account_id.clone();
    let (faces, mut people) = blocking(move || {
        let photo = head.content_hash;
        let faces = reader.faces_for_hash(photo, &model)?;
        let people = match account {
            Some(account) => crate::people::people_in_photo(&reader, &account, &model, photo)?,
            None => Default::default(),
        };
        Ok((faces, people))
    })
    .await?;
    let boxes: Vec<_> = (0u32..)
        .zip(faces.iter().flatten())
        .map(|(seq, face)| {
            json!({ "box": face.rect, "score": face.score, "person": people.remove(&seq) })
        })
        .collect();
    Ok(Json(json!({
        "name": name,
        "scanned": faces.is_some(),
        "faces": boxes,
    }))
    .into_response())
}

#[derive(Debug, Deserialize)]
pub struct TrashActionRequest {
    pub name: String,
}

fn trash_json(principal: &Principal, detail: &lg_core::index::ObjectVersion) -> serde_json::Value {
    json!({
        "name": visible_name(principal, &detail.name),
        "size": detail.size,
        "version": detail.version,
        "content_hash": detail.content_hash.to_hex(),
        "mime_type": content_type_for_name(&detail.name),
        "kind": media_kind(&detail.name),
        "created_at_unix_ms": detail.created_at_unix_ms,
        "deleted_at_unix_ms": detail.deleted_at_unix_ms,
        "expires_at_unix_ms": detail.deleted_at_unix_ms.map(|deleted| {
            deleted.saturating_add(lg_core::engine::TRASH_RETENTION.as_millis() as u64)
        }),
    })
}

/// List recoverable objects. This is owner-scoped and never exposes internal
/// account prefixes to the caller.
pub async fn list_trash(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> ApiResult<Response> {
    let principal = authenticate_scoped(&state, &headers, "objects:read")?;
    let limit = query.limit.unwrap_or(120).clamp(1, 10_000);
    let internal_prefix = scoped_prefix(&principal, &query.prefix)?;
    let internal_after = query
        .after
        .as_deref()
        .map(|value| scoped_name(&principal, value))
        .transpose()?;
    let reader = state.reader();
    let details = blocking(move || {
        Ok(reader.list_trash(&internal_prefix, internal_after.as_deref(), limit)?)
    })
    .await?;
    // A short page is the last one: no cursor, so clients need not request an
    // empty page to find the end.
    let next_after = if details.len() < limit {
        None
    } else {
        details
            .last()
            .map(|detail| visible_name(&principal, &detail.name))
    };
    let objects = details
        .iter()
        .map(|detail| trash_json(&principal, detail))
        .collect::<Vec<_>>();
    Ok(Json(json!({ "objects": objects, "next_after": next_after })).into_response())
}

/// Restore one visible object name from trash.
pub async fn restore_trash(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<TrashActionRequest>,
) -> ApiResult<Response> {
    let principal = authenticate_mutating(&state, &headers)?;
    check_writable(&state)?;
    check_backup_idle(&state)?;
    let name = scoped_name(&principal, &req.name)?;
    let engine = state.engine();
    let reader = state.reader();
    let last_lsn = blocking(move || {
        reader.verify_trash(std::slice::from_ref(&name))?;
        let mut guard = engine_lock(&engine)?;
        enforce_restore_quota(&guard, &principal, std::slice::from_ref(&name))?;
        let lsn = guard
            .restore_verified_with_lsn(&name)?
            .ok_or_else(|| ApiError::not_found("no recoverable object by that name"))?;
        let quota = account_quota(&guard, &principal).unwrap_or_default();
        fit_old_versions(&mut guard, quota);
        Ok(lsn)
    })
    .await?;
    push_sync_replication(&state, last_lsn).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Restore every recoverable object in the authenticated owner's library.
pub async fn restore_all_trash(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let principal = authenticate_mutating(&state, &headers)?;
    check_writable(&state)?;
    check_backup_idle(&state)?;
    let prefix = scoped_prefix(&principal, "")?;
    let engine = state.engine();
    let reader = state.reader();
    let last_lsn = blocking(move || {
        let names = |trash: Vec<lg_core::index::ObjectVersion>| -> Vec<String> {
            trash.into_iter().map(|version| version.name).collect()
        };
        reader.verify_trash(&names(reader.list_trash(&prefix, None, usize::MAX)?))?;
        let mut guard = engine_lock(&engine)?;
        let trash = names(guard.index().list_trash(&prefix, None, usize::MAX)?);
        enforce_restore_quota(&guard, &principal, &trash)?;
        let lsn = guard
            .restore_all_verified_with_lsn(&prefix)?
            .ok_or_else(|| ApiError::not_found("trash is empty"))?;
        let quota = account_quota(&guard, &principal).unwrap_or_default();
        fit_old_versions(&mut guard, quota);
        Ok(lsn)
    })
    .await?;
    push_sync_replication(&state, last_lsn).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Permanently purge one recoverable object name.
pub async fn purge_trash(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<TrashActionRequest>,
) -> ApiResult<Response> {
    let principal = authenticate_mutating(&state, &headers)?;
    check_writable(&state)?;
    check_backup_idle(&state)?;
    let name = scoped_name(&principal, &req.name)?;
    let engine = state.engine();
    let last_lsn = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        guard
            .purge_with_lsn(&name)?
            .ok_or_else(|| ApiError::not_found("no recoverable object by that name"))
    })
    .await?;
    push_sync_replication(&state, last_lsn).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Permanently purge all recoverable objects owned by the caller.
pub async fn purge_all_trash(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let principal = authenticate_mutating(&state, &headers)?;
    check_writable(&state)?;
    check_backup_idle(&state)?;
    let prefix = scoped_prefix(&principal, "")?;
    let engine = state.engine();
    let last_lsn = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        guard
            .purge_all_with_lsn(&prefix)?
            .ok_or_else(|| ApiError::not_found("trash is empty"))
    })
    .await?;
    push_sync_replication(&state, last_lsn).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub(crate) fn check_writable(state: &AppState) -> ApiResult<()> {
    if state.is_replica() {
        return Err(ApiError::read_only_replica(
            state
                .config()
                .follow
                .as_ref()
                .map(|f| f.primary_url.as_str()),
        ));
    }
    Ok(())
}

/// Pushed history is accepted only by a node configured to receive it and not
/// since promoted. A primary that accepted pushed records would let any
/// credential holder splice history into its journal.
fn check_receiver(state: &AppState) -> ApiResult<()> {
    if state.config().accept_sync_replication && !state.replication().is_promoted() {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::FORBIDDEN,
        "replication_receive_disabled",
        "this node does not accept pushed replication history",
    ))
}

pub(crate) fn check_backup_idle(state: &AppState) -> ApiResult<()> {
    if state.backups().is_active() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "backup_in_progress",
            "maintenance is paused while a verified backup is being published",
        ));
    }
    Ok(())
}

pub async fn put_object(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    let principal = authenticate_mutating(&state, &headers)?;
    check_writable(&state)?;
    state.metrics().requests.fetch_add(1, RELAXED);
    validate_name(&name)?;

    let _upload_permit = state
        .upload_permits()
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::engine_unusable())?;

    let token = headers
        .get(IDEMPOTENCY_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let internal_name = scoped_name(&principal, &name)?;
    let declared_len = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let (tx, rx) = mpsc::channel::<UploadMessage>(UPLOAD_CHANNEL_DEPTH);
    let engine = state.engine();
    let committer = state.committer();
    let task_name = internal_name;
    let max_object_bytes = state.config().max_object_bytes;

    // Start the consumer first: the channel is bounded, so the producer below
    // needs somebody draining it.
    let commit = tokio::task::spawn_blocking(move || -> Result<Committed, ApiError> {
        // Admission, briefly under the engine.
        let stager = {
            let mut guard = engine_lock(&engine)?;
            if let Some(key) = token.as_deref() {
                if let Some(committed) = guard.idempotent_commit(&task_name, key)? {
                    return Ok(committed);
                }
            }
            let budget = object_write_budget(&guard, &principal, &task_name, max_object_bytes)?;
            if let Some(size) = declared_len {
                check_upload_budget(size, budget)?;
            } else if account_quota(&guard, &principal)?.is_some() {
                return Err(ApiError::new(
                    StatusCode::LENGTH_REQUIRED,
                    "length_required",
                    "Content-Length is required for uploads to a bounded account",
                ));
            }
            guard.begin_put(&task_name)?
        };

        // Streaming, without the engine: a slow client delays only itself.
        let staged = stage_outside_engine(&engine, stager, ChannelReader::new(rx))?;

        // Commit, briefly under the engine and sharing an fsync with
        // concurrent commits. Other writes may have committed while this one
        // streamed, so the budget is checked again against the bytes
        // actually staged.
        committer.run(move |engine| {
            let admitted = object_write_budget(engine, &principal, &task_name, max_object_bytes)
                .and_then(|budget| check_upload_budget(staged.size(), budget));
            if let Err(e) = admitted {
                engine.abandon_upload(staged.session_id());
                return Err(e);
            }
            let committed = engine.commit_put(staged, Vec::new(), token.as_deref(), None, None)?;
            let quota = account_quota(engine, &principal).unwrap_or_default();
            fit_old_versions(engine, quota);
            Ok(committed)
        })
    });

    let bytes_in = forward_upload(body, tx, declared_len).await;

    let committed = commit.await.map_err(|_| ApiError::engine_unusable())??;

    push_sync_replication(&state, committed.lsn).await?;

    Metrics::incr(&state.metrics().puts, 1);
    Metrics::incr(&state.metrics().bytes_in, bytes_in);
    state.notify_indexers();

    let mut response = ObjectResponse::from(committed);
    response.name = name;
    Ok((StatusCode::CREATED, Json(response)).into_response())
}

#[derive(Debug, Deserialize)]
pub struct ObjectQuery {
    /// An older version of the object instead of the current one.
    pub version: Option<u64>,
}

pub async fn get_object(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Query(query): Query<ObjectQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let principal = authenticate_scoped(&state, &headers, "objects:read")?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let reader = state.reader();
    let task_name = scoped_name(&principal, &name)?;

    let (plan, blob_reader) = blocking(move || {
        let plan = match query.version {
            Some(version) => reader.read_plan_of(&task_name, version)?,
            None => reader.read_plan(&task_name)?,
        };
        let blob_reader = reader.blob_reader();
        Ok((plan, blob_reader))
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

    if range_header.is_none() {
        let etag = format!("\"{}\"", head.content_hash.to_hex());
        if if_none_match_matches(&headers, &etag) {
            let mut response = StatusCode::NOT_MODIFIED.into_response();
            apply_object_headers(response.headers_mut(), &head);
            return Ok(response);
        }
    }

    if let Some(range_raw) = range_header {
        match parse_range(&range_raw, head.size) {
            Some(Ok((start, end))) => {
                let range_len = end - start + 1;
                if matches!(plan.body, lg_core::engine::ReadBody::Inline(_)) {
                    let bytes = blocking(move || {
                        let mut out = Vec::new();
                        blob_reader.stream_range_owned_chunks(&plan, start, end, |chunk| {
                            out = chunk;
                            Ok(())
                        })?;
                        Ok(out)
                    })
                    .await?;
                    Metrics::incr(&state.metrics().gets, 1);
                    Metrics::incr(&state.metrics().bytes_out, range_len);
                    let mut response = Body::from(bytes).into_response();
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

                let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(DOWNLOAD_CHANNEL_DEPTH);
                tokio::task::spawn_blocking(move || {
                    if let Err(e) =
                        blob_reader.stream_range_owned_chunks(&plan, start, end, |chunk| {
                            tx.blocking_send(Ok(Bytes::from(chunk)))
                                .map_err(|_| io::Error::other("client disconnected"))
                        })
                    {
                        let _ = tx.blocking_send(Err(io::Error::other(e.to_string())));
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

    // Fast path for small inline objects: verify and return bytes directly
    // without allocating a streaming mpsc channel or a second blocking task.
    if matches!(plan.body, lg_core::engine::ReadBody::Inline(_)) {
        let bytes = blocking(move || {
            let verified = blob_reader.resolve_inline(&plan)?.unwrap_or_default();
            Ok(verified)
        })
        .await?;
        Metrics::incr(&state.metrics().gets, 1);
        Metrics::incr(&state.metrics().bytes_out, head.size);
        let mut response = Body::from(bytes).into_response();
        *response.status_mut() = StatusCode::OK;
        apply_object_headers(response.headers_mut(), &head);
        return Ok(response);
    }

    let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(DOWNLOAD_CHANNEL_DEPTH);
    tokio::task::spawn_blocking(move || {
        if let Err(e) = blob_reader.stream_owned_chunks(&plan, |chunk| {
            tx.blocking_send(Ok(Bytes::from(chunk)))
                .map_err(|_| io::Error::other("client disconnected"))
        }) {
            // Verification failed partway. The response is already committed to
            // a 200, so the body simply stops short of Content-Length and the
            // client rejects it.
            let _ = tx.blocking_send(Err(io::Error::other(e.to_string())));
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
    Query(query): Query<ObjectQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let principal = authenticate_scoped(&state, &headers, "objects:read")?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let internal_name = scoped_name(&principal, &name)?;
    let reader = state.reader();
    let head = blocking(move || {
        Ok(match query.version {
            Some(version) => reader.live_version(&internal_name, version)?,
            None => reader.head(&internal_name)?,
        })
    })
    .await?;
    let Some(head) = head else {
        return Err(ApiError::not_found(format!("no live object named {name}")));
    };

    let etag = format!("\"{}\"", head.content_hash.to_hex());
    if if_none_match_matches(&headers, &etag) {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        apply_object_headers(response.headers_mut(), &head);
        return Ok(response);
    }

    let mut response = StatusCode::OK.into_response();
    apply_object_headers(response.headers_mut(), &head);
    Ok(response)
}

/// Content type of an encoded thumbnail, or `None` if a cached file was cut off
/// or is something else.
fn thumbnail_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xff, 0xd8]) && bytes.ends_with(&[0xff, 0xd9]) {
        return Some("image/jpeg");
    }
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let declared = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    (declared.saturating_add(8) <= bytes.len()).then_some("image/webp")
}

/// JPEG, unless the image is really see-through. The WebP encoder is lossless
/// only, which makes a photo about five times larger.
fn encode_thumbnail(thumbnail: &image::DynamicImage) -> image::ImageResult<Vec<u8>> {
    let mut output = std::io::Cursor::new(Vec::new());
    let transparent =
        thumbnail.color().has_alpha() && thumbnail.to_rgba8().pixels().any(|pixel| pixel[3] < 255);
    if transparent {
        thumbnail.write_to(&mut output, image::ImageFormat::WebP)?;
    } else {
        let rgb = thumbnail.to_rgb8();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, 80).encode_image(&rgb)?;
    }
    Ok(output.into_inner())
}

/// Generate a bounded photo thumbnail on demand. Thumbnail files are derived
/// cache state and are never needed for replay. Encrypted vaults deliberately
/// keep the result in memory so a plaintext cache cannot bypass at-rest
/// encryption.
pub async fn thumbnail(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let principal = authenticate_scoped(&state, &headers, "objects:read")?;
    let internal_name = scoped_name(&principal, &name)?;
    let _thumb_permit = state
        .thumbnail_permits()
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::engine_unusable())?;
    let reader = state.reader();
    let durability = state.durability();
    let cache = state.cache().clone();
    let cache_root = state.data_root().join("cache").join("thumbnails");
    let persist_cache = state.config().encryption_key.is_none();
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    enum ThumbnailOutcome {
        NotModified(String),
        Bytes(String, Arc<[u8]>),
    }
    let outcome = blocking(move || {
        use lg_core::durability::Durability as _;
        use std::io::Write as _;

        let plan = reader
            .read_plan(&internal_name)?
            .ok_or_else(|| ApiError::not_found("object not found"))?;
        if media_kind(&internal_name) != "photo" {
            return Err(ApiError::bad_request(
                "thumbnails are currently available for photos only",
            ));
        }
        if plan.head.size > 16 * 1024 * 1024 {
            return Err(ApiError::payload_too_large(
                "thumbnail source exceeds the bounded 16 MiB decoder limit",
            ));
        }
        let hash_hex = plan.head.content_hash.to_hex();
        let etag = format!("\"thumb-v3-{hash_hex}\"");
        if let Some(raw) = if_none_match.as_deref() {
            let matched = raw.split(',').any(|candidate| {
                let candidate = candidate.trim();
                let candidate = candidate.strip_prefix("W/").unwrap_or(candidate);
                candidate == "*" || candidate == etag
            });
            if matched {
                return Ok(ThumbnailOutcome::NotModified(etag));
            }
        }
        let cache_path = cache_root.join(format!("{hash_hex}.v3"));
        let key = crate::cache::ThumbnailKey {
            content_hash: hash_hex.clone(),
            width: 320,
            height: 320,
            format_version: 3,
        };
        let result = cache.get_or_generate_thumbnail(key, || {
            if persist_cache {
                if let Ok(cached) = std::fs::read(&cache_path) {
                    if thumbnail_type(&cached).is_some() {
                        return Ok(std::sync::Arc::<[u8]>::from(cached));
                    }
                }
            }

            let mut source = Vec::with_capacity(plan.head.size.min(16 * 1024 * 1024) as usize);
            reader
                .blob_reader()
                .stream(&plan, &mut source)
                .map_err(thumbnail_failure)?;
            let (decoded, orientation) = crate::search::decode_photo(&source).map_err(|error| {
                crate::cache::ThumbnailFailure::new(
                    crate::cache::ThumbnailFailureKind::Corrupt,
                    format!("image decode failed: {error}"),
                )
            })?;
            let mut thumbnail = decoded.thumbnail(320, 320);
            thumbnail.apply_orientation(orientation);
            let bytes = encode_thumbnail(&thumbnail).map_err(|error| {
                crate::cache::ThumbnailFailure::new(
                    crate::cache::ThumbnailFailureKind::Internal,
                    format!("thumbnail encode failed: {error}"),
                )
            })?;

            if persist_cache && std::fs::create_dir_all(&cache_root).is_ok() {
                // Version 1 ignored the photo's orientation, and version 2 was
                // several times larger.
                for old in ["webp", "v2.webp"] {
                    let _ = std::fs::remove_file(cache_root.join(format!("{hash_hex}.{old}")));
                }
                // Derived cache: write atomically via rename so readers never
                // see a partial file, without issuing costly fsyncs per photo.
                let temp = cache_root.join(format!(".{hash_hex}.tmp"));
                if let Ok(mut file) = std::fs::File::create(&temp) {
                    if file.write_all(&bytes).is_ok() {
                        drop(file);
                        let _ = durability.atomic_replace(&temp, &cache_path);
                    } else {
                        drop(file);
                        let _ = std::fs::remove_file(&temp);
                    }
                }
            }
            Ok(std::sync::Arc::<[u8]>::from(bytes))
        });
        result
            .map(|bytes| ThumbnailOutcome::Bytes(etag, bytes))
            .map_err(thumbnail_api_error)
    })
    .await?;

    match outcome {
        ThumbnailOutcome::NotModified(etag) => {
            let mut response = StatusCode::NOT_MODIFIED.into_response();
            set_header(response.headers_mut(), "etag", etag);
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("private, max-age=3600"),
            );
            Ok(response)
        }
        ThumbnailOutcome::Bytes(etag, bytes) => {
            let content_type = thumbnail_type(&bytes).unwrap_or("application/octet-stream");
            let mut response = (StatusCode::OK, Bytes::from_owner(bytes)).into_response();
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static(content_type),
            );
            set_header(response.headers_mut(), "etag", etag);
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("private, max-age=3600"),
            );
            Ok(response)
        }
    }
}

fn thumbnail_failure(error: lg_core::Error) -> crate::cache::ThumbnailFailure {
    use crate::cache::ThumbnailFailureKind as Kind;

    let kind = match &error {
        lg_core::Error::BlobMissing { .. } => Kind::Missing,
        lg_core::Error::BlobCorrupt { .. }
        | lg_core::Error::ChecksumMismatch { .. }
        | lg_core::Error::ChunkLenMismatch { .. }
        | lg_core::Error::WrongKey => Kind::Corrupt,
        _ => Kind::Internal,
    };
    crate::cache::ThumbnailFailure::new(kind, error.to_string())
}

fn thumbnail_api_error(error: crate::cache::ThumbnailFailure) -> ApiError {
    use crate::cache::ThumbnailFailureKind as Kind;

    match error.kind {
        Kind::Missing => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "data_missing",
            error.message,
        ),
        Kind::Corrupt => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "data_corrupt",
            error.message,
        ),
        Kind::Internal => {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", error.message)
        }
    }
}

pub async fn delete_object(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let principal = authenticate_mutating(&state, &headers)?;
    check_writable(&state)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let internal_name = scoped_name(&principal, &name)?;
    let committer = state.committer();
    let maybe_lsn = committer
        .run_async(move |engine| Ok(engine.delete_with_lsn(&internal_name)?))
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
    let principal = authenticate_mutating(&state, &headers)?;
    check_writable(&state)?;
    let internal_name = scoped_name(&principal, &req.name)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let engine = state.engine();
    let name = internal_name;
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
    let principal = authenticate_mutating(&state, &headers)?;
    check_writable(&state)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let _upload_permit = state
        .upload_permits()
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::engine_unusable())?;

    let (tx, rx) = mpsc::channel::<UploadMessage>(UPLOAD_CHANNEL_DEPTH);
    let engine = state.engine();
    let id = session_id.clone();
    let max_object_bytes = state.config().max_object_bytes;
    let declared_len = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());

    let stage = tokio::task::spawn_blocking(move || -> Result<(lg_core::Blake3, u32), ApiError> {
        let session_budget = |guard: &DaemonEngine| -> ApiResult<u64> {
            let session = guard
                .session(&id)?
                .ok_or_else(|| ApiError::not_found("upload session not found"))?;
            ensure_session_name_owned(&session.name, &principal)?;
            let budget = object_write_budget(guard, &principal, &session.name, max_object_bytes)?;
            // What other open uploads have staged is spoken for. At commit
            // each of them is held to the quota alone, so the first ones to
            // finish win.
            let staged_elsewhere = match account_quota(guard, &principal)? {
                Some((prefix, _)) => guard.index().session_usage(&prefix, &id)?,
                None => 0,
            };
            Ok(budget.saturating_sub(staged_elsewhere))
        };
        // Admission under the engine; the chunk body is read without it.
        let stager = {
            let mut guard = engine_lock(&engine)?;
            let budget = session_budget(&guard)?;
            guard.begin_stage_chunk(&id, seq, budget)?
        };
        let staged = stager.write_with_hint(
            ChannelReader::new(rx),
            declared_len.and_then(|n| usize::try_from(n).ok()),
        )?;
        let mut guard = engine_lock(&engine)?;
        let budget = session_budget(&guard)?;
        Ok(guard.record_staged_chunk(staged, budget)?)
    });

    forward_upload(body, tx, declared_len).await;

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
    let principal = authenticate_scoped(&state, &headers, "objects:write")?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let reader = state.reader();
    let id = session_id.clone();
    let task_principal = principal.clone();
    let (session, chunk_count) = blocking(move || {
        let index = reader.index_reader()?;
        let Some(sess) = index.session(&id)? else {
            return Err(ApiError::not_found("upload session not found"));
        };
        ensure_session_name_owned(&sess.name, &task_principal)?;
        let chunks = index.session_chunks(&id)?;
        Ok((sess, chunks.len()))
    })
    .await?;

    Ok(Json(SessionStatusResponse {
        session_id: session.session_id,
        name: visible_name(&principal, &session.name),
        bytes: session.bytes,
        chunk_count,
        created_at_unix_ms: session.created_at_unix_ms,
        updated_at_unix_ms: session.updated_at_unix_ms,
    })
    .into_response())
}

pub async fn commit_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let principal = authenticate_mutating(&state, &headers)?;
    check_writable(&state)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let engine = state.engine();
    let committer = state.committer();
    let id = session_id.clone();
    let max_object_bytes = state.config().max_object_bytes;
    let task_principal = principal.clone();
    let committed = blocking(move || {
        // Admit and build detached verifier briefly under the engine; chunk
        // reading, BLAKE3 verification, and AEAD decryption run outside it.
        let session_committer = {
            let mut guard = engine_lock(&engine)?;
            let session = guard
                .session(&id)?
                .ok_or_else(|| ApiError::not_found("upload session not found"))?;
            ensure_session_name_owned(&session.name, &task_principal)?;
            let budget =
                object_write_budget(&guard, &task_principal, &session.name, max_object_bytes)?;
            check_upload_budget(guard.upload_session_size(&id)?, budget)?;
            guard.begin_commit_upload_session(&id)?
        };
        let prepared = session_committer.prepare()?;
        committer.run(move |engine| {
            let session = engine
                .session(&id)?
                .ok_or_else(|| ApiError::not_found("upload session not found"))?;
            ensure_session_name_owned(&session.name, &task_principal)?;
            let budget =
                object_write_budget(engine, &task_principal, &session.name, max_object_bytes)?;
            check_upload_budget(engine.upload_session_size(&id)?, budget)?;
            let committed = engine.finish_commit_upload_session(prepared, Vec::new())?;
            let quota = account_quota(engine, &task_principal).unwrap_or_default();
            fit_old_versions(engine, quota);
            Ok(committed)
        })
    })
    .await?;

    push_sync_replication(&state, committed.lsn).await?;

    Metrics::incr(&state.metrics().puts, 1);
    Metrics::incr(&state.metrics().bytes_in, committed.size);
    state.notify_indexers();

    let mut response = ObjectResponse::from(committed);
    response.name = visible_name(&principal, &response.name);
    Ok((StatusCode::CREATED, Json(response)).into_response())
}

pub async fn abort_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let principal = authenticate_mutating(&state, &headers)?;
    check_writable(&state)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let engine = state.engine();
    let id = session_id.clone();
    let aborted = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        let Some(session) = guard.session(&id)? else {
            return Err(ApiError::not_found("upload session not found"));
        };
        ensure_session_name_owned(&session.name, &principal)?;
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

#[derive(Debug, Clone, Copy)]
struct AccountStorage {
    quota_bytes: Option<u64>,
    usage_bytes: u64,
    old_version_bytes: u64,
    node_capacity_bytes: u64,
    node_used_bytes: u64,
    node_available_bytes: u64,
    node_logical_usage_bytes: u64,
}

/// Read the derived logical usage for an authenticated owner. The journaled
/// account quota is read from the token store, while usage is rebuilt from the
/// owner-scoped index so the dashboard and upload admission use the same
/// durable accounting.
async fn account_storage(state: &AppState, account_id: Option<&str>) -> ApiResult<AccountStorage> {
    let quota_bytes = account_id.and_then(|id| {
        state
            .tokens()
            .read()
            .account_by_id(id)
            .and_then(|account| account.quota_bytes)
    });
    let prefix = account_id.map(|id| format!("users/{id}/"));
    let reader = state.reader();
    blocking(move || {
        let index = reader.index_reader()?;
        let index_stats = index.stats()?;
        let (usage_bytes, old_version_bytes) = match prefix {
            Some(prefix) => (
                index.logical_usage(&prefix)?,
                index.old_version_usage(&prefix)?,
            ),
            None => (0, 0),
        };
        drop(index);
        let volume = reader.volume_stats()?;
        Ok(AccountStorage {
            quota_bytes,
            usage_bytes,
            old_version_bytes,
            node_capacity_bytes: volume.capacity_bytes,
            node_used_bytes: volume.used_bytes,
            node_available_bytes: volume.available_bytes,
            node_logical_usage_bytes: index_stats.logical_bytes,
        })
    })
    .await
}

pub(crate) fn authenticate(state: &AppState, headers: &HeaderMap) -> ApiResult<Principal> {
    let principal = authenticate_any(state, headers)?;
    if principal.must_change_password {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "password_reset_required",
            "change your temporary password before using this endpoint",
        ));
    }
    Ok(principal)
}

fn authenticate_any(state: &AppState, headers: &HeaderMap) -> ApiResult<Principal> {
    let value = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let cookie = headers.get(header::COOKIE).and_then(|v| v.to_str().ok());
    state.principal(value, cookie).inspect_err(|_| {
        Metrics::incr(&state.metrics().errors, 1);
    })
}

fn authenticate_password_reset(state: &AppState, headers: &HeaderMap) -> ApiResult<Principal> {
    let principal = authenticate_any(state, headers)?;
    if !principal.must_change_password {
        return Err(ApiError::bad_request("password reset is not required"));
    }
    if state.config().allow_anonymous {
        return Err(ApiError::unauthorized(
            "an authenticated browser session is required",
        ));
    }
    if headers.get(header::AUTHORIZATION).is_some() {
        return Err(ApiError::unauthorized(
            "use the browser session for password reset",
        ));
    }
    let cookie = headers.get(header::COOKIE).and_then(|v| v.to_str().ok());
    let csrf = headers.get("x-csrf-token").and_then(|v| v.to_str().ok());
    let Some((_, expected)) = state.session(cookie) else {
        return Err(ApiError::unauthorized("browser session expired"));
    };
    if csrf != Some(expected.as_str()) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "csrf_required",
            "a valid X-CSRF-Token header is required for browser mutations",
        ));
    }
    Ok(principal)
}

pub(crate) fn authenticate_scoped(
    state: &AppState,
    headers: &HeaderMap,
    scope: &str,
) -> ApiResult<Principal> {
    require_scope(authenticate(state, headers)?, scope)
}

pub(crate) fn authenticate_mutating(state: &AppState, headers: &HeaderMap) -> ApiResult<Principal> {
    let principal = authenticate_scoped(state, headers, "objects:write")?;
    // The explicit anonymous mode is used only for local development and the
    // in-process test harness. It has no browser session to carry a CSRF token.
    if state.config().allow_anonymous {
        return Ok(principal);
    }
    // Only a bearer credential exempts the request: any other Authorization
    // header (Basic from a proxy, say) leaves the cookie as the credential,
    // and a browser attaches cookies to cross-site requests.
    let has_bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("Bearer "));
    if has_bearer {
        return Ok(principal);
    }

    let cookie = headers.get(header::COOKIE).and_then(|v| v.to_str().ok());
    let csrf = headers.get("x-csrf-token").and_then(|v| v.to_str().ok());
    let Some((_, expected)) = state.session(cookie) else {
        return Err(ApiError::unauthorized("browser session expired"));
    };
    if csrf != Some(expected.as_str()) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "csrf_required",
            "a valid X-CSRF-Token header is required for browser mutations",
        ));
    }
    Ok(principal)
}

pub(crate) fn scoped_name(principal: &Principal, name: &str) -> ApiResult<String> {
    validate_name(name)?;
    Ok(match principal.owner_prefix() {
        Some(prefix) => format!("{prefix}/{name}"),
        None => name.to_string(),
    })
}

pub(crate) fn scoped_prefix(principal: &Principal, prefix: &str) -> ApiResult<String> {
    if prefix.is_empty() {
        return Ok(principal
            .owner_prefix()
            .map(|value| format!("{value}/"))
            .unwrap_or_default());
    }
    scoped_name(principal, prefix)
}

pub(crate) fn visible_name(principal: &Principal, name: &str) -> String {
    let Some(prefix) = principal.owner_prefix() else {
        return name.to_string();
    };
    name.strip_prefix(&format!("{prefix}/"))
        .unwrap_or(name)
        .to_string()
}

fn ext_eq_any(ext: &str, candidates: &[&str]) -> bool {
    candidates.iter().any(|c| ext.eq_ignore_ascii_case(c))
}

fn media_kind(name: &str) -> &'static str {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return "other";
    };
    if ext_eq_any(ext, &["jpg", "jpeg", "png", "gif", "webp", "avif", "heic"]) {
        "photo"
    } else if ext_eq_any(ext, &["mp4", "mov", "mkv", "webm", "avi", "m4v"]) {
        "video"
    } else if ext_eq_any(ext, &["mp3", "wav", "flac", "ogg", "m4a", "aac"]) {
        "audio"
    } else if ext_eq_any(ext, &["zip", "tar", "gz", "bz2", "xz", "7z", "rar"]) {
        "archive"
    } else if ext_eq_any(
        ext,
        &[
            "rs", "ts", "tsx", "js", "jsx", "py", "go", "java", "c", "cpp",
        ],
    ) {
        "code"
    } else if ext_eq_any(
        ext,
        &["pdf", "doc", "docx", "txt", "md", "rtf", "xls", "xlsx"],
    ) {
        "document"
    } else {
        "other"
    }
}

fn ensure_session_name_owned(session_name: &str, principal: &Principal) -> ApiResult<()> {
    if let Some(prefix) = principal.owner_prefix() {
        let matches = session_name
            .strip_prefix(prefix.as_str())
            .is_some_and(|rest| rest.starts_with('/'));
        if !matches {
            return Err(ApiError::not_found("upload session not found"));
        }
    }
    Ok(())
}

/// The durable account record, read under the engine.
fn stored_account(
    engine: &DaemonEngine,
    account_id: &str,
) -> ApiResult<Option<crate::auth::Account>> {
    let Some(stored) = engine.config(&format!("{}{account_id}", crate::auth::ACCOUNT_PREFIX))?
    else {
        return Ok(None);
    };
    serde_json::from_str(&stored)
        .map(Some)
        .map_err(|_| ApiError::engine_unusable())
}

pub(crate) fn account_quota(
    engine: &DaemonEngine,
    principal: &Principal,
) -> ApiResult<Option<(String, u64)>> {
    let Some(account_id) = &principal.account_id else {
        return Ok(None);
    };
    let account = stored_account(engine, account_id)?
        .ok_or_else(|| ApiError::unauthorized("account is no longer available"))?;
    if !account.enabled || account.must_change_password {
        return Err(ApiError::unauthorized("account is not permitted to write"));
    }
    Ok(account
        .quota_bytes
        .map(|quota| (format!("users/{account_id}/"), quota)))
}

/// The quota of the account a Drop link writes into. The link is the
/// credential, so the account's own password state does not matter, but a
/// disabled or deleted account takes no more uploads.
fn drop_account_quota(engine: &DaemonEngine, account_id: &str) -> ApiResult<Option<(String, u64)>> {
    match stored_account(engine, account_id)? {
        Some(account) if account.enabled => Ok(account
            .quota_bytes
            .map(|quota| (format!("users/{account_id}/"), quota))),
        _ => Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "drop_target_unavailable",
            "the account this magic drop link writes into is not available",
        )),
    }
}

/// Bytes `name` may hold within `quota`, crediting the version it replaces.
fn quota_budget(
    engine: &DaemonEngine,
    quota: Option<(String, u64)>,
    name: &str,
    maximum: u64,
) -> ApiResult<u64> {
    let Some((prefix, quota)) = quota else {
        return Ok(maximum);
    };
    let current = engine.index().logical_usage(&prefix)?;
    let replaced = engine.head(name)?.map(|version| version.size).unwrap_or(0);
    Ok(maximum.min(quota.saturating_sub(current.saturating_sub(replaced))))
}

/// Let the longest replaced versions go until what is left fits beside the
/// account's current files. Called with a write that has just committed, so
/// the write never fails for it; the next one tries again.
pub(crate) fn fit_old_versions(engine: &mut DaemonEngine, quota: Option<(String, u64)>) {
    let Some((prefix, quota)) = quota else {
        return;
    };
    let fitted = (|| -> lg_core::Result<()> {
        let keep = quota.saturating_sub(engine.index().logical_usage(&prefix)?);
        while engine.trim_old_versions(&prefix, keep)?.is_some() {}
        Ok(())
    })();
    if let Err(error) = fitted {
        tracing::warn!(%error, "could not remove old versions beyond the account's quota");
    }
}

// Call only with the writer lock held, and retain it through the commit.
pub(crate) fn object_write_budget(
    engine: &DaemonEngine,
    principal: &Principal,
    name: &str,
    maximum: u64,
) -> ApiResult<u64> {
    quota_budget(engine, account_quota(engine, principal)?, name, maximum)
}

/// The reserved root under which every account's library lives.
const ACCOUNT_NAMESPACE: &str = "users/";

/// The account a Drop prefix writes into: `users/<id>` or anything below it.
/// Only an administrator chooses a prefix, so only an administrator can point
/// a Drop link into an account.
fn drop_target_account(prefix: &str) -> Option<&str> {
    prefix
        .strip_prefix(ACCOUNT_NAMESPACE)?
        .split('/')
        .next()
        .filter(|id| !id.is_empty())
}

pub(crate) fn check_upload_budget(size: u64, maximum: u64) -> ApiResult<()> {
    if size > maximum {
        return Err(lg_core::Error::ObjectTooLarge { size, max: maximum }.into());
    }
    Ok(())
}

fn enforce_restore_quota(
    engine: &DaemonEngine,
    principal: &Principal,
    names: &[String],
) -> ApiResult<()> {
    let Some((prefix, quota)) = account_quota(engine, principal)? else {
        return Ok(());
    };
    let mut total = engine.index().logical_usage(&prefix)?;
    for name in names {
        if let Some(restored) = engine
            .versions(name)?
            .into_iter()
            .max_by_key(|version| version.version)
        {
            let previous = engine.head(name)?.map(|version| version.size).unwrap_or(0);
            total = total.saturating_sub(previous).saturating_add(restored.size);
        }
    }
    check_upload_budget(total, quota)?;
    Ok(())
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

pub(crate) async fn head_of(
    state: &AppState,
    name: &str,
) -> ApiResult<Option<lg_core::index::ObjectVersion>> {
    let reader = state.reader();
    let name = name.to_string();
    blocking(move || Ok(reader.head(&name)?)).await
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
        content_type_for_name(&head.name).to_string(),
    );
    set_header(
        headers,
        "x-lg-media-kind",
        media_kind(&head.name).to_string(),
    );
    set_header(
        headers,
        "etag",
        format!("\"{}\"", head.content_hash.to_hex()),
    );
    set_header(headers, "x-lg-version", head.version.to_string());
    set_header(headers, "x-lg-object-id", hex16(&head.object_id.0));
    set_header(headers, "x-lg-lsn", head.lsn.to_string());
    set_header(
        headers,
        "x-lg-created-at-ms",
        head.created_at_unix_ms.to_string(),
    );
    set_header(headers, "accept-ranges", "bytes".to_string());
}

fn content_type_for_name(name: &str) -> &'static str {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return "application/octet-stream";
    };
    if ext_eq_any(ext, &["jpg", "jpeg"]) {
        "image/jpeg"
    } else if ext.eq_ignore_ascii_case("png") {
        "image/png"
    } else if ext.eq_ignore_ascii_case("webp") {
        "image/webp"
    } else if ext.eq_ignore_ascii_case("avif") {
        "image/avif"
    } else if ext_eq_any(ext, &["mp4", "m4v"]) {
        "video/mp4"
    } else if ext.eq_ignore_ascii_case("mov") {
        "video/quicktime"
    } else if ext.eq_ignore_ascii_case("webm") {
        "video/webm"
    } else if ext.eq_ignore_ascii_case("mp3") {
        "audio/mpeg"
    } else if ext.eq_ignore_ascii_case("wav") {
        "audio/wav"
    } else if ext.eq_ignore_ascii_case("flac") {
        "audio/flac"
    } else if ext.eq_ignore_ascii_case("pdf") {
        "application/pdf"
    } else if ext.eq_ignore_ascii_case("json") {
        "application/json"
    } else if ext_eq_any(ext, &["txt", "md", "csv"]) {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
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
pub(crate) async fn blocking<T, F>(f: F) -> ApiResult<T>
where
    F: FnOnce() -> ApiResult<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| ApiError::engine_unusable())?
}

/// Forward complete bodies explicitly. Dropping this future closes the channel
/// without Complete, so the blocking consumer aborts rather than committing EOF.
///
/// Small TCP/HTTP2 data frames are coalesced up to [`UPLOAD_COALESCE_BYTES`]
/// before waking the blocking writer, and a single pinned idle timer is reset
/// per frame rather than allocating a new timer entry on every frame.
async fn forward_upload(
    mut body: Body,
    tx: mpsc::Sender<UploadMessage>,
    expected: Option<u64>,
) -> u64 {
    let mut bytes = 0u64;
    let mut pending = BytesMut::new();
    let idle = tokio::time::sleep(UPLOAD_IDLE_TIMEOUT);
    tokio::pin!(idle);

    loop {
        idle.as_mut()
            .reset(tokio::time::Instant::now() + UPLOAD_IDLE_TIMEOUT);
        let frame = tokio::select! {
            biased;
            _ = tx.closed() => return bytes,
            frame = body.frame() => frame,
            _ = &mut idle => {
                let _ = tx.send(UploadMessage::Error(idle_upload_error())).await;
                return bytes;
            }
        };
        let Some(frame) = frame else { break };
        match frame {
            Ok(frame) => {
                if let Ok(data) = frame.into_data() {
                    if data.is_empty() {
                        continue;
                    }
                    bytes = bytes.saturating_add(data.len() as u64);
                    if expected.is_some_and(|size| bytes > size) {
                        let _ = tx
                            .send(UploadMessage::Error(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "body exceeds Content-Length",
                            )))
                            .await;
                        return bytes;
                    }
                    if pending.is_empty() && data.len() >= UPLOAD_COALESCE_BYTES {
                        if tx.send(UploadMessage::Data(data)).await.is_err() {
                            return bytes;
                        }
                    } else {
                        if pending.is_empty() {
                            let reserve =
                                expected
                                    .and_then(|total| {
                                        usize::try_from(total.saturating_sub(
                                            bytes.saturating_sub(data.len() as u64),
                                        ))
                                        .ok()
                                    })
                                    .unwrap_or(UPLOAD_COALESCE_BYTES)
                                    .min(UPLOAD_COALESCE_BYTES);
                            pending.reserve(reserve.max(data.len()));
                        }
                        pending.extend_from_slice(&data);
                        if pending.len() >= UPLOAD_COALESCE_BYTES {
                            let chunk = pending.split().freeze();
                            if tx.send(UploadMessage::Data(chunk)).await.is_err() {
                                return bytes;
                            }
                        }
                    }
                }
            }
            Err(error) => {
                let _ = tx
                    .send(UploadMessage::Error(io::Error::other(error.to_string())))
                    .await;
                return bytes;
            }
        }
    }
    if !pending.is_empty()
        && tx
            .send(UploadMessage::Data(pending.freeze()))
            .await
            .is_err()
    {
        return bytes;
    }
    let message = if expected.is_some_and(|size| size != bytes) {
        UploadMessage::Error(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "body does not match Content-Length",
        ))
    } else {
        UploadMessage::Complete
    };
    let _ = tx.send(message).await;
    bytes
}

/// Take the engine lock.
/// Stream a staged upload into the blob store without holding the engine,
/// abandoning its session if staging fails.
fn stage_outside_engine(
    engine: &Arc<Mutex<DaemonEngine>>,
    stager: lg_core::upload::Stager<
        lg_core::durability::PlatformDurability,
        lg_core::chunk::FixedChunker,
    >,
    reader: ChannelReader,
) -> ApiResult<lg_core::upload::StagedUpload> {
    let session_id = stager.session_id().to_string();
    match stager.write(reader) {
        Ok(staged) => Ok(staged),
        Err(e) => {
            engine.lock().abandon_upload(&session_id);
            Err(e.into())
        }
    }
}

/// How long an upload body may go without delivering a byte. Staging no
/// longer holds the engine, but a stalled client still holds a blocking
/// thread, a session, and pinned chunks.
const UPLOAD_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

fn idle_upload_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "no upload data for {} seconds",
            UPLOAD_IDLE_TIMEOUT.as_secs()
        ),
    )
}

/// Lock the engine for a request that reads or writes through its index.
/// An index left behind by a failed apply is caught up from the journal first.
pub(crate) fn engine_lock(
    engine: &Arc<Mutex<DaemonEngine>>,
) -> ApiResult<parking_lot::MutexGuard<'_, DaemonEngine>> {
    let mut guard = engine.lock();
    guard.ensure_index_current()?;
    Ok(guard)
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
    let follower = state.replication_peer(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
    )?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let engine = state.engine();
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let from_lsn = query.from_lsn;
    // Asking for `from_lsn` acknowledges everything before it; compaction
    // keeps what the slowest recent follower still needs.
    state.replication().record_ack(&follower, from_lsn);

    let (records, history_floor_lsn, source_next_lsn) = blocking(move || {
        let guard = engine_lock(&engine)?;
        let history_floor_lsn = guard.journal_history_floor()?;
        if from_lsn < history_floor_lsn {
            return Ok((Vec::new(), history_floor_lsn, guard.next_lsn()));
        }
        let records = guard.read_records_from(from_lsn, limit)?;
        if let Some((first, _)) = records.first() {
            if *first != from_lsn {
                return Err(lg_core::Error::LsnGap {
                    expected: from_lsn,
                    got: *first,
                }
                .into());
            }
        } else if from_lsn < guard.next_lsn() {
            return Err(lg_core::Error::LsnGap {
                expected: from_lsn,
                got: guard.next_lsn(),
            }
            .into());
        }
        for pair in records.windows(2) {
            if pair[1].0 != pair[0].0 + 1 {
                return Err(lg_core::Error::LsnGap {
                    expected: pair[0].0 + 1,
                    got: pair[1].0,
                }
                .into());
            }
        }
        Ok((records, history_floor_lsn, guard.next_lsn()))
    })
    .await?;

    if from_lsn < history_floor_lsn {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "replication_resync_required",
            format!("requested lsn {from_lsn} is below retained history floor {history_floor_lsn}"),
        ));
    }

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

    let ending_lsn = dtos.last().map(|item| item.lsn);
    let continuation_lsn = ending_lsn.map_or(from_lsn, |lsn| lsn + 1);
    let has_more = continuation_lsn < source_next_lsn;
    Ok(Json(crate::replication::ReplicationResponse {
        requested_lsn: from_lsn,
        first_lsn: dtos.first().map(|item| item.lsn),
        ending_lsn,
        continuation_lsn,
        history_floor_lsn,
        resync_required: false,
        records: dtos,
        has_more,
        source_next_lsn: Some(source_next_lsn),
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
    state.authorize_replication_push(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
    )?;
    check_receiver(&state)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let engine = state.engine();
    let tokens = state.tokens().clone();
    let tracker = state.replication().clone();
    let next_lsn = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        // Re-checked under the engine: a promotion that won the engine first
        // must not be followed by one more replicated record.
        if tracker.is_promoted() {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "replication_receive_disabled",
                "this node was promoted and no longer accepts pushed history",
            ));
        }
        let record = Record::decode(payload.kind, &payload.payload, payload.lsn)?
            .ok_or_else(|| ApiError::bad_request("unknown record kind in sync commit"))?;
        guard.apply_replicated_record(payload.lsn, &record)?;
        crate::auth::refresh_after_replicated(&tokens, &record, &guard)?;
        Ok(guard.next_lsn())
    })
    .await?;

    let mut response = StatusCode::NO_CONTENT.into_response();
    set_header(
        response.headers_mut(),
        "x-lg-next-lsn",
        next_lsn.to_string(),
    );
    Ok(response)
}

/// Largest body the replicated blob route accepts: one full chunk plus the
/// AEAD overhead an encrypted chunk carries. Axum's 2 MiB extractor default
/// would refuse every full-size chunk.
pub const REPLICATED_BLOB_BODY_LIMIT: usize =
    lg_core::chunk::CHUNK_SIZE + lg_core::crypto::CRYPTO_OVERHEAD;

/// Largest body the sync-commit route accepts. The record payload travels as
/// a JSON array of byte values, at most four characters per byte (`255,`),
/// and a record may be as large as the journal frame limit.
pub const SYNC_COMMIT_BODY_LIMIT: usize = 4 * lg_core::journal::MAX_RECORD_LEN + 64 * 1024;

/// Records read from the local journal per batch while catching a synchronous
/// follower up, so one write never loads a whole backlog into memory.
const SYNC_PUSH_PAGE: usize = 64;
const SYNC_CHUNK_CONCURRENCY: usize = 4;

fn sync_error(kind: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, kind, message)
}

/// Make the synchronous follower hold this node's journal through `target_lsn`.
///
/// Serialized through `sync_replication_gate` so concurrent commits sharing a
/// group fsync never race into `409 LsnGap` on the follower and later commits
/// already covered by an earlier push return immediately.
///
/// On first contact or after any error, performs a full overlap check against
/// the follower before advancing; in steady state, pushes directly from the
/// last confirmed `next_lsn` and verifies `X-LG-Next-LSN` (1 RTT per write).
pub async fn push_sync_replication(state: &AppState, target_lsn: u64) -> ApiResult<()> {
    let Some(follow_cfg) = &state.config().sync_follower else {
        return Ok(());
    };
    let client = state
        .sync_client(follow_cfg)
        .map_err(|e| sync_error("sync_replication_error", e))?;
    let base = follow_cfg.primary_url.trim_end_matches('/');
    let token = follow_cfg.token.as_deref();

    let mut confirmed_gate = state.sync_replication_gate().lock().await;
    if confirmed_gate.is_some_and(|next| next > target_lsn) {
        return Ok(());
    }

    // Attempt once using the cached follower position when available; if the
    // follower was reset or restarted (LsnGap), clear the cache and re-sync
    // cleanly from its live `/v1/health` position with overlap verification.
    let mut attempts = 0usize;
    loop {
        attempts += 1;
        let used_cached = confirmed_gate.is_some();
        let start_next = match *confirmed_gate {
            Some(cached) => cached,
            None => {
                let follower_next_lsn = sync_follower_next_lsn(&client, base, token).await?;
                let overlap = if follower_next_lsn > target_lsn {
                    Some(target_lsn)
                } else {
                    follower_next_lsn.checked_sub(1)
                };
                if let Some(lsn) = overlap {
                    let engine = state.engine();
                    let record = blocking(move || {
                        let guard = engine_lock(&engine)?;
                        guard.record_at(lsn)?.ok_or_else(|| {
                            sync_error(
                                "sync_replication_history_gap",
                                format!(
                                    "record at lsn {lsn} is no longer retained here to compare"
                                ),
                            )
                        })
                    })
                    .await?;
                    push_sync_record(&client, base, token, lsn, &record).await?;
                }
                if follower_next_lsn > target_lsn {
                    *confirmed_gate = Some(follower_next_lsn);
                    state
                        .replication()
                        .record_ack(&format!("sync:{base}"), follower_next_lsn);
                    return Ok(());
                }
                follower_next_lsn
            }
        };

        let result = push_sync_range(state, &client, base, token, start_next, target_lsn).await;
        match result {
            Ok(verified_next) => {
                *confirmed_gate = Some(verified_next);
                state
                    .replication()
                    .record_ack(&format!("sync:{base}"), verified_next);
                return Ok(());
            }
            Err(err) => {
                *confirmed_gate = None;
                if used_cached && attempts == 1 && err.kind == "sync_replication_error" {
                    continue;
                }
                return Err(err);
            }
        }
    }
}

async fn push_sync_range(
    state: &AppState,
    client: &reqwest::Client,
    base: &str,
    token: Option<&str>,
    start_next: u64,
    target_lsn: u64,
) -> ApiResult<u64> {
    let mut next = start_next;
    let mut observed_next: Option<u64> = None;

    while next <= target_lsn {
        let page = usize::try_from(target_lsn - next)
            .map_or(SYNC_PUSH_PAGE, |remaining| remaining.saturating_add(1))
            .min(SYNC_PUSH_PAGE);
        let engine = state.engine();
        let from = next;
        let records = blocking(move || {
            let guard = engine_lock(&engine)?;
            Ok(guard.read_records_from(from, page)?)
        })
        .await?;
        if records.is_empty() {
            return Err(sync_error(
                "sync_replication_history_gap",
                format!("no record at lsn {next} to send"),
            ));
        }
        for (lsn, record) in records {
            if lsn != next {
                return Err(sync_error(
                    "sync_replication_lsn_gap",
                    format!("expected lsn {next}, got {lsn}"),
                ));
            }
            if let Record::ObjectCommit(commit) = &record {
                if let JournalBody::Chunked(chunks) = &commit.body {
                    push_sync_chunks_concurrent(state, client, base, token, chunks).await?;
                }
            }
            observed_next = push_sync_record(client, base, token, lsn, &record).await?;
            next += 1;
        }
    }

    let verified_next = match observed_next {
        Some(n) if n > target_lsn => n,
        _ => sync_follower_next_lsn(client, base, token).await?,
    };
    if verified_next <= target_lsn {
        return Err(sync_error(
            "sync_replication_target_not_reached",
            format!(
                "follower next_lsn is {verified_next}, target requires {}",
                target_lsn + 1
            ),
        ));
    }
    Ok(verified_next)
}

async fn push_sync_chunks_concurrent(
    state: &AppState,
    client: &reqwest::Client,
    base: &str,
    token: Option<&str>,
    chunks: &[lg_core::journal::ChunkRef],
) -> ApiResult<()> {
    if chunks.len() <= 1 {
        if let Some(chunk) = chunks.first() {
            push_sync_chunk(state, client, base, token, chunk.hash).await?;
        }
        return Ok(());
    }
    let mut seen = std::collections::HashSet::with_capacity(chunks.len());
    let mut iter = chunks
        .iter()
        .filter_map(|chunk| seen.insert(chunk.hash).then_some(chunk.hash));
    let mut in_flight = tokio::task::JoinSet::new();
    let base = base.to_string();
    let token = token.map(str::to_owned);
    loop {
        while in_flight.len() < SYNC_CHUNK_CONCURRENCY {
            let Some(hash) = iter.next() else { break };
            let state = state.clone();
            let client = client.clone();
            let base = base.clone();
            let token = token.clone();
            in_flight.spawn(async move {
                push_sync_chunk(&state, &client, &base, token.as_deref(), hash).await
            });
        }
        let Some(res) = in_flight.join_next().await else {
            break;
        };
        match res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                in_flight.abort_all();
                return Err(e);
            }
            Err(e) => {
                in_flight.abort_all();
                return Err(sync_error("sync_replication_error", e.to_string()));
            }
        }
    }
    Ok(())
}

fn with_replication_token(
    request: reqwest::RequestBuilder,
    token: Option<&str>,
) -> reqwest::RequestBuilder {
    match token {
        Some(token) => request.header("Authorization", format!("Bearer {token}")),
        None => request,
    }
}

async fn sync_follower_next_lsn(
    client: &reqwest::Client,
    base: &str,
    token: Option<&str>,
) -> ApiResult<u64> {
    let response = with_replication_token(client.get(format!("{base}/v1/health")), token)
        .send()
        .await
        .map_err(|e| {
            sync_error(
                "sync_replication_timeout",
                format!("follower unreachable: {e}"),
            )
        })?;
    if !response.status().is_success() {
        return Err(sync_error(
            "sync_replication_error",
            format!(
                "follower health check failed with HTTP {}",
                response.status()
            ),
        ));
    }
    let body: serde_json::Value = response.json().await.map_err(|e| {
        sync_error(
            "sync_replication_error",
            format!("follower health response is not JSON: {e}"),
        )
    })?;
    body.get("next_lsn")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            sync_error(
                "sync_replication_error",
                "follower health response has no next_lsn",
            )
        })
}

async fn push_sync_chunk(
    state: &AppState,
    client: &reqwest::Client,
    base: &str,
    token: Option<&str>,
    hash: lg_core::Blake3,
) -> ApiResult<()> {
    // Verified through the lock-free reader: a slow follower must not hold
    // the engine, and every writer behind it, while a chunk is read.
    let reader = state.reader();
    let data = blocking(move || {
        let pack_entry = reader.index_reader()?.pack_entry(&hash)?;
        let chunk = lg_core::engine::ResolvedChunk {
            hash,
            len: 0,
            pack_entry,
        };
        Ok(reader.blob_reader().fetch_chunk(&chunk)?)
    })
    .await?;
    let url = format!("{base}/v1/blobs/{}", hash.to_hex());
    let response = with_replication_token(client.put(url).body(data), token)
        .send()
        .await
        .map_err(|e| sync_error("sync_replication_timeout", e.to_string()))?;
    if !response.status().is_success() {
        return Err(sync_error(
            "sync_replication_error",
            format!(
                "follower rejected blob {}: HTTP {}",
                hash.to_hex(),
                response.status()
            ),
        ));
    }
    Ok(())
}

async fn push_sync_record(
    client: &reqwest::Client,
    base: &str,
    token: Option<&str>,
    lsn: u64,
    record: &Record,
) -> ApiResult<Option<u64>> {
    let payload = record
        .encode()
        .map_err(|e| sync_error("sync_replication_error", e.to_string()))?;
    let request = client
        .post(format!("{base}/v1/replication/sync-commit"))
        .json(&SyncCommitPayload {
            lsn,
            kind: record.kind(),
            payload,
        });
    let response = with_replication_token(request, token)
        .send()
        .await
        .map_err(|e| sync_error("sync_replication_timeout", e.to_string()))?;
    let status = response.status();
    if status.is_success() {
        let next_lsn = response
            .headers()
            .get("x-lg-next-lsn")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        return Ok(next_lsn);
    }
    let kind = response
        .json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|body| body.get("kind")?.as_str().map(str::to_owned));
    if kind.as_deref() == Some("replication_history_diverged") {
        return Err(sync_error(
            "sync_replication_history_diverged",
            format!(
                "follower holds a different record at lsn {lsn}; it needs a full resync before it can acknowledge writes"
            ),
        ));
    }
    Err(sync_error(
        "sync_replication_error",
        format!("follower rejected the record at lsn {lsn}: HTTP {status}"),
    ))
}

pub async fn get_blob(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(hash_str): Path<String>,
) -> ApiResult<Response> {
    // Raw content-addressed chunks are a replication repair transport, not a
    // user API. Requiring the dedicated scope prevents a user who learns a
    // global hash from bypassing owner-scoped object authorization.
    state.authorize_replication(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
    )?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let hash = lg_core::hash::Blake3::from_hex(&hash_str)
        .ok_or_else(|| ApiError::bad_request("invalid blob hex hash"))?;

    // One verified read through the lock-free reader: the bytes that were
    // hashed are the bytes sent. A chunk is at most one 4 MiB payload plus
    // AEAD overhead, so it is held in memory once rather than streamed while
    // holding the engine, which used to stall every writer behind a slow peer.
    let reader = state.reader();
    let bytes = blocking(move || {
        let pack_entry = reader.index_reader()?.pack_entry(&hash)?;
        let chunk = lg_core::engine::ResolvedChunk {
            hash,
            len: 0,
            pack_entry,
        };
        match reader.blob_reader().fetch_chunk(&chunk) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(lg_core::Error::BlobMissing { .. }) => Ok(None),
            Err(lg_core::Error::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    })
    .await?;
    let Some(bytes) = bytes else {
        return Err(ApiError::not_found("blob not found"));
    };

    let mut response = Body::from(bytes).into_response();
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
    // Delivering a chunk is a push: a pull credential may read chunks, never
    // write them. The chunk is verified against its address before taking the
    // engine lock so corrupt payloads never contend on the writer mutex.
    state.authorize_replication_push(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
    )?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let hash = lg_core::hash::Blake3::from_hex(&hash_str)
        .ok_or_else(|| ApiError::bad_request("invalid blob hex hash"))?;
    let engine = state.engine();

    blocking(move || {
        let actual = lg_core::Blake3::of(&body);
        if actual != hash {
            return Err(lg_core::Error::ChecksumMismatch {
                expected: hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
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
    require_admin_mutating(&state, &headers)?;
    check_writable(&state)?;
    check_backup_idle(&state)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let older_than_ms = req
        .as_ref()
        .and_then(|r| r.older_than_ms)
        .unwrap_or(86_400_000);
    // An explicit floor is an operator override; otherwise keep what the
    // checkpoint and the slowest recent follower need.
    let retention_floor = req.as_ref().and_then(|r| r.retention_floor_lsn);
    let follower_lsn = state.replication().slowest_follower_lsn();

    let engine = state.engine();
    let stats = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        let floor = retention_floor.or_else(|| {
            crate::replication::retention_floor(
                guard.index().checkpoint_lsn().unwrap_or(None),
                follower_lsn,
            )
        });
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

/// Promote this node to primary while it runs.
///
/// Promotion is what a replica is for, so unlike other mutations it is
/// accepted from one. The role records are made durable first, then
/// replication is stopped, both under the engine: a pulled or pushed record is
/// applied under the engine and checks the flag first, so none can land after
/// the node starts accepting its own writes. The record naming this node keeps
/// it a primary across restarts, whatever flags it is started with.
pub async fn promote(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    require_admin_mutating(&state, &headers)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let engine = state.engine();
    let tracker = state.replication().clone();
    let (node_id, next_lsn) = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        let next_lsn = guard.next_lsn();
        let node_id = guard.node_id().to_string();
        guard.begin_group()?;
        let result = (|| -> lg_core::Result<()> {
            guard.set_config("replication.role", "primary")?;
            guard.set_config("replication.promoted_at_lsn", &next_lsn.to_string())?;
            guard.set_config("replication.follow_url", "")?;
            guard.set_config(crate::replication::PROMOTED_NODE_KEY, &node_id)?;
            Ok(())
        })();
        let finish = guard.finish_group();
        result?;
        finish?;
        tracker.mark_promoted();
        Ok((node_id, next_lsn))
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
    require_admin_mutating(&state, &headers)?;
    check_writable(&state)?;
    check_backup_idle(&state)?;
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

#[derive(Debug, Serialize)]
pub struct ScrubResponse {
    pub blobs_checked: u64,
    pub bytes_checked: u64,
    pub corrupt: Vec<String>,
    pub packed_blobs_checked: u64,
    pub packed_bytes_checked: u64,
    pub packed_corrupt: Vec<String>,
    pub strays: Vec<String>,
    pub referenced_chunks_checked: u64,
    /// Chunks a retained manifest needs that are present nowhere.
    pub missing: Vec<String>,
    pub inline_checked: u64,
    /// `object_id:version` of inline bodies that fail their manifest hash.
    pub inline_corrupt: Vec<String>,
    pub inline_unverified: u64,
    pub journal_segments_checked: u64,
    /// Closed journal segments with an unreadable record.
    pub journal_damage: Vec<String>,
    pub clean: bool,
}

/// Run a read-only integrity scrub, including loose and packed payloads.
pub async fn scrub(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    // A scrub reads every payload in the store. A browser must not be able
    // to start one on an administrator's behalf from another site.
    require_admin_mutating(&state, &headers)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let worker_state = state.clone();
    let report = blocking(move || Ok(crate::scrub::run(&worker_state, None)?)).await?;

    Ok(Json(ScrubResponse {
        clean: report.is_clean(),
        referenced_chunks_checked: report.referenced_chunks_checked,
        missing: report.missing.iter().map(|hash| hash.to_hex()).collect(),
        inline_checked: report.inline_checked,
        inline_corrupt: report
            .inline_corrupt
            .iter()
            .map(|(object_id, version)| format!("{}:{version}", hex16(&object_id.0)))
            .collect(),
        inline_unverified: report.inline_unverified,
        journal_segments_checked: report.journal_segments_checked,
        journal_damage: report
            .journal_damage
            .iter()
            .map(|path| path.display().to_string())
            .collect(),
        blobs_checked: report.blobs_checked,
        bytes_checked: report.bytes_checked,
        corrupt: report.corrupt.iter().map(|hash| hash.to_hex()).collect(),
        packed_blobs_checked: report.packed_blobs_checked,
        packed_bytes_checked: report.packed_bytes_checked,
        packed_corrupt: report
            .packed_corrupt
            .iter()
            .map(|hash| hash.to_hex())
            .collect(),
        strays: report
            .strays
            .iter()
            .map(|path| path.display().to_string())
            .collect(),
    })
    .into_response())
}

#[derive(Debug, Deserialize, Default)]
pub struct GcRequest {
    /// Collect. Without it the request is a preview: the same selection is
    /// made and reported, and nothing is removed.
    #[serde(default)]
    pub apply: bool,
}

#[derive(Debug, Serialize)]
pub struct GcResponse {
    /// True for a preview: the counts are what a collection would do.
    pub dry_run: bool,
    pub chunks_claimed: u64,
    pub blobs_removed: u64,
    pub packed_blobs_removed: u64,
    pub blobs_absent: u64,
    pub chunks_pinned: u64,
}

/// Preview, or with `"apply": true` run, garbage collection through the
/// durable engine path. Previewing is the default so an operator sees what a
/// collection would remove before anything is.
pub async fn gc(
    State(state): State<AppState>,
    headers: HeaderMap,
    req: Option<Json<GcRequest>>,
) -> ApiResult<Response> {
    require_admin_mutating(&state, &headers)?;
    check_writable(&state)?;
    check_backup_idle(&state)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let now_ms = crate::now_unix_ms();
    let apply = req.as_ref().is_some_and(|Json(body)| body.apply);
    let engine = state.engine();
    let (purged, stats) = blocking(move || {
        if apply {
            let purged = crate::purge_expired(&engine, now_ms)?;
            Ok((purged, engine_lock(&engine)?.collect_garbage(now_ms)?))
        } else {
            Ok((None, engine_lock(&engine)?.preview_garbage(now_ms)?))
        }
    })
    .await?;
    if let Some(lsn) = purged {
        push_sync_replication(&state, lsn).await?;
    }
    if apply {
        Metrics::incr(&state.metrics().gc_outcomes, 1);
    }

    Ok(Json(GcResponse {
        dry_run: stats.dry_run,
        chunks_claimed: stats.chunks_claimed,
        blobs_removed: stats.blobs_removed,
        packed_blobs_removed: stats.packed_blobs_removed,
        blobs_absent: stats.blobs_absent,
        chunks_pinned: stats.chunks_pinned,
    })
    .into_response())
}

/// Detailed sanitized diagnostics require administrator authorization.
#[derive(Debug, Default, Deserialize)]
pub struct DiagnosticsQuery {
    #[serde(default)]
    pub fresh: bool,
}

pub async fn diagnostics(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<DiagnosticsQuery>,
) -> ApiResult<Response> {
    // `fresh` forces a full scrub of the store. A browser sends cookies with a
    // cross-site navigation, so from a browser session it takes the CSRF
    // check (and the mutation rate limit) like any other expensive action.
    let _principal = if query.fresh {
        require_admin_mutating(&state, &headers)?
    } else {
        require_admin(authenticate(&state, &headers)?)?
    };
    let snapshot = blocking(move || {
        if query.fresh {
            crate::diagnostics::collect_fresh(&state).map_err(ApiError::from)
        } else {
            crate::diagnostics::collect(&state).map_err(ApiError::from)
        }
    })
    .await?;
    Ok(Json(snapshot).into_response())
}

#[derive(Debug, Deserialize)]
pub struct BackupStartRequest {
    pub name: String,
    /// Back up even if some files can no longer be read in full. Without it
    /// such a backup fails and names them.
    #[serde(default)]
    pub allow_damaged: bool,
}

pub async fn start_backup(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<BackupStartRequest>,
) -> ApiResult<Response> {
    let principal = require_admin_mutating(&state, &headers)?;
    check_writable(&state)?;
    let on_damage = if req.allow_damaged {
        lg_core::backup::OnDamage::Accept
    } else {
        lg_core::backup::OnDamage::Refuse
    };
    let job_id = state
        .backups()
        .start(
            state.engine(),
            req.name,
            on_damage,
            principal.account_id.clone(),
        )
        .map_err(|message| ApiError::new(StatusCode::CONFLICT, "backup_busy", message))?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "job_id": job_id, "status": "running" })),
    )
        .into_response())
}

pub async fn backup_status(
    State(state): State<AppState>,
    Path(job_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let _principal = require_admin(authenticate(&state, &headers)?)?;
    let job = state
        .backups()
        .status(&job_id)
        .ok_or_else(|| ApiError::not_found("backup job not found"))?;
    Ok(Json(job).into_response())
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

struct DropReservation {
    tokens: Arc<parking_lot::RwLock<crate::auth::TokenStore>>,
    id: String,
    bytes: u64,
}

impl DropReservation {
    fn reserve(&mut self, bytes: u64) -> ApiResult<()> {
        self.tokens
            .read()
            .try_reserve_quota(&self.id, bytes)
            .map_err(ApiError::payload_too_large)?;
        self.bytes = self.bytes.saturating_add(bytes);
        Ok(())
    }

    fn committed(&mut self, durable_bytes: u64) {
        let mut tokens = self.tokens.write();
        tokens.reconcile_quota(&self.id, durable_bytes);
        tokens.release_quota(&self.id, self.bytes);
        self.bytes = 0;
    }
}

impl Drop for DropReservation {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.tokens.read().release_quota(&self.id, self.bytes);
        }
    }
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

    let _upload_permit = state
        .upload_permits()
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::engine_unusable())?;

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
    let prefix = token.prefix.trim_matches('/');
    let full_name = if prefix.is_empty() {
        clean_name
    } else {
        format!("{prefix}/{clean_name}")
    };
    validate_name(&full_name)?;
    // The uploader chooses the name below the prefix, so a link whose prefix
    // is not inside an account must not reach into one: every account's
    // library lives under `users/<id>/`.
    let target_account = drop_target_account(prefix).map(str::to_owned);
    if target_account.is_none() && full_name.starts_with(ACCOUNT_NAMESPACE) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "drop_name_reserved",
            "magic drop uploads may not be named into an account library",
        ));
    }

    let upfront_len = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let mut reservation = DropReservation {
        tokens: state.tokens().clone(),
        id: token_id.clone(),
        bytes: 0,
    };
    if let Some(len) = upfront_len {
        reservation.reserve(len)?;
    }

    let (tx, rx) = mpsc::channel::<UploadMessage>(UPLOAD_CHANNEL_DEPTH);
    let engine = state.engine();
    let task_name = full_name.clone();

    let quota_scope = token_id.clone();
    let quota_max = token.max_bytes;
    let committer = state.committer();
    let commit = tokio::task::spawn_blocking(move || -> Result<(Committed, u64), ApiError> {
        // A link pointed into an account spends that account's quota too,
        // admitted and rechecked under the engine like the account's own
        // uploads.
        let stager = {
            let mut guard = engine_lock(&engine)?;
            if let Some(account) = target_account.as_deref() {
                let quota = drop_account_quota(&guard, account)?;
                let bounded = quota.is_some();
                let budget = quota_budget(&guard, quota, &task_name, u64::MAX)?;
                match upfront_len {
                    Some(size) => check_upload_budget(size, budget)?,
                    None if bounded => {
                        return Err(ApiError::new(
                            StatusCode::LENGTH_REQUIRED,
                            "length_required",
                            "Content-Length is required for uploads to a bounded account",
                        ))
                    }
                    None => {}
                }
            }
            guard.begin_put(&task_name)?
        };
        let staged = stage_outside_engine(&engine, stager, ChannelReader::new(rx))?;
        // The durable quota is checked and recorded with the commit, under
        // the engine, so concurrent drops cannot both spend the same bytes.
        committer.run(move |engine| {
            if let Some(account) = target_account.as_deref() {
                let admitted = drop_account_quota(engine, account)
                    .and_then(|quota| quota_budget(engine, quota, &task_name, u64::MAX))
                    .and_then(|budget| check_upload_budget(staged.size(), budget));
                if let Err(e) = admitted {
                    engine.abandon_upload(staged.session_id());
                    return Err(e);
                }
            }
            let committed =
                engine.commit_put(staged, Vec::new(), None, Some(&quota_scope), quota_max)?;
            if let Some(account) = target_account.as_deref() {
                let quota = drop_account_quota(engine, account).unwrap_or_default();
                fit_old_versions(engine, quota);
            }
            let durable_bytes = engine.quota_usage(&quota_scope)?;
            Ok((committed, durable_bytes))
        })
    });

    let mut body = body;
    let mut streamed_bytes = 0u64;
    let mut quota_exceeded = false;
    let mut body_failed = false;
    let mut pending = BytesMut::new();
    let idle = tokio::time::sleep(UPLOAD_IDLE_TIMEOUT);
    tokio::pin!(idle);

    loop {
        idle.as_mut()
            .reset(tokio::time::Instant::now() + UPLOAD_IDLE_TIMEOUT);
        let frame = tokio::select! {
            biased;
            _ = tx.closed() => {
                body_failed = true;
                break;
            }
            frame = body.frame() => frame,
            _ = &mut idle => {
                body_failed = true;
                let _ = tx.send(UploadMessage::Error(idle_upload_error())).await;
                break;
            }
        };
        let Some(frame) = frame else { break };
        match frame {
            Ok(frame) => {
                if let Ok(data) = frame.into_data() {
                    if data.is_empty() {
                        continue;
                    }
                    let chunk_len = data.len() as u64;
                    streamed_bytes = streamed_bytes.saturating_add(chunk_len);

                    if upfront_len.is_none() {
                        if reservation.reserve(chunk_len).is_err() {
                            quota_exceeded = true;
                            let _ = tx
                                .send(UploadMessage::Error(io::Error::new(
                                    io::ErrorKind::PermissionDenied,
                                    "magic drop upload quota exceeded",
                                )))
                                .await;
                            break;
                        }
                    } else if upfront_len.is_some_and(|length| streamed_bytes > length) {
                        body_failed = true;
                        let _ = tx
                            .send(UploadMessage::Error(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "body exceeds Content-Length",
                            )))
                            .await;
                        break;
                    }
                    if pending.is_empty() && data.len() >= UPLOAD_COALESCE_BYTES {
                        if tx.send(UploadMessage::Data(data)).await.is_err() {
                            body_failed = true;
                            break;
                        }
                    } else {
                        if pending.is_empty() {
                            pending.reserve(UPLOAD_COALESCE_BYTES.max(data.len()));
                        }
                        pending.extend_from_slice(&data);
                        if pending.len() >= UPLOAD_COALESCE_BYTES {
                            let chunk = pending.split().freeze();
                            if tx.send(UploadMessage::Data(chunk)).await.is_err() {
                                body_failed = true;
                                break;
                            }
                        }
                    }
                }
            }
            Err(e) => {
                body_failed = true;
                let _ = tx
                    .send(UploadMessage::Error(io::Error::other(e.to_string())))
                    .await;
                break;
            }
        }
    }
    if !quota_exceeded
        && !body_failed
        && !pending.is_empty()
        && tx
            .send(UploadMessage::Data(pending.freeze()))
            .await
            .is_err()
    {
        body_failed = true;
    }
    if !quota_exceeded && !body_failed {
        let message = if upfront_len.is_some_and(|length| length != streamed_bytes) {
            UploadMessage::Error(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "body does not match Content-Length",
            ))
        } else {
            UploadMessage::Complete
        };
        let _ = tx.send(message).await;
    }
    drop(tx);

    let commit_res = commit.await.map_err(|_| ApiError::engine_unusable());
    if quota_exceeded {
        return Err(ApiError::payload_too_large(
            "magic drop upload quota exceeded",
        ));
    }

    let (committed, durable_bytes) = match commit_res? {
        Ok(c) => c,
        Err(e) => {
            if e.kind == "index_behind" {
                // Retain the conservative charge until restart replays the
                // durable quota record. It must not become free capacity.
                reservation.bytes = 0;
            }
            return Err(e);
        }
    };

    reservation.committed(durable_bytes);
    // The quota record is the second record in the shared commit boundary.
    // Wait for that record too, otherwise the Drop response could claim a
    // durable quota that the follower has not reached.
    push_sync_replication(&state, committed.lsn.saturating_add(1)).await?;

    state.metrics().requests.fetch_add(1, RELAXED);
    state.notify_indexers();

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

/// POST /v1/drop-tokens - Mint a new drop token (Administrator only).
pub async fn create_drop_token(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateDropTokenRequest>,
) -> ApiResult<Response> {
    require_admin_mutating(&state, &headers)?;
    check_writable(&state)?;

    let engine = state.engine();
    let label = req.label;
    let prefix = crate::auth::normalize_drop_prefix(&req.prefix)
        .map_err(|reason| ApiError::new(StatusCode::BAD_REQUEST, "invalid_drop_prefix", reason))?;
    let expires = req.expires_in_secs;
    let max_bytes = req.max_bytes;

    let token = blocking(move || {
        let mut guard = engine_lock(&engine)?;
        if let Some(account) = drop_target_account(&prefix) {
            if stored_account(&guard, account)?.is_none() {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_drop_prefix",
                    "the drop prefix names an account that does not exist",
                ));
            }
        }
        crate::auth::mint_drop_token(&mut *guard, &label, &prefix, expires, max_bytes)
            .map_err(ApiError::from)
    })
    .await?;

    state.tokens().write().add_drop_token(token.clone());
    state.metrics().requests.fetch_add(1, RELAXED);

    Ok((StatusCode::CREATED, Json(token)).into_response())
}

/// GET /v1/drop-tokens - List all drop tokens (Administrator only).
pub async fn list_drop_tokens(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    require_admin(authenticate(&state, &headers)?)?;
    state.metrics().requests.fetch_add(1, RELAXED);

    let tokens = state.tokens().read().list_drop_tokens().to_vec();
    Ok(Json(tokens).into_response())
}
