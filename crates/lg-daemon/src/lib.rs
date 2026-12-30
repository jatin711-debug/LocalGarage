//! The daemon: an HTTP endpoint over the storage engine.
//!
//! The engine is synchronous, because fsync is. So this layer does two things
//! carefully:
//!
//! - Engine calls run on blocking tasks, never on the async runtime.
//! - The engine sits behind a mutex, so every request is serialized against
//!   every other one.
//!
//! That second point is a real throughput limit and worth being explicit about.
//! It exists because `rusqlite::Connection` is `Send` but not `Sync`, which
//! makes the whole engine unshareable by reference. DESIGN.md already names the
//! fix: one writer connection plus a small read pool, so index lookups take a
//! short internal lock and the expensive part of a read — fetching and verifying
//! blobs — runs concurrently. Correctness first; this is a performance problem,
//! and it is contained to one line of type.
//!
//! Bodies stream in both directions. Buffering would be simpler and would throw
//! away the property the write path exists for.

pub mod api_error;
pub mod auth;
pub mod backup;
pub mod body;
pub mod cache;
pub mod diagnostics;
pub mod discovery;
pub mod drop_ui;
pub mod faces;
pub mod group;
pub mod metrics;
pub mod nat;
pub mod p2p;
pub mod people;
pub mod photo_dates;
pub mod rate_limit;
pub mod replication;
pub mod retry;
pub mod routes;
pub mod search;
pub mod tls;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue};
use axum::middleware::{self, Next};
use axum::response::Response;
use parking_lot::{Mutex, RwLock};

use lg_core::chunk::FixedChunker;
use lg_core::durability::PlatformDurability;
use lg_core::engine::Engine;
use lg_core::NodeId;

use crate::api_error::ApiError;
use crate::auth::{Principal, TokenStore};
use crate::metrics::Metrics;
use crate::rate_limit::RateLimiter;
use crate::replication::FollowConfig;
use crate::tls::TlsConfig;

pub type DaemonEngine = Engine<PlatformDurability, FixedChunker>;

#[derive(Debug, Clone, Default)]
pub struct RecoverySnapshot {
    pub records_applied: u64,
    pub sessions_swept: u64,
    pub staging_swept: u64,
    pub journal_truncated: bool,
}

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub bind: SocketAddr,
    /// Largest object body accepted. Not a quota; a guard against a runaway
    /// client filling the volume in one request.
    ///
    /// A logical object length, so `u64` on every target: the 64 GiB default
    /// does not fit a 32-bit `usize`. Where it exceeds the platform's address
    /// size, a single request body is further capped at `usize::MAX` by the
    /// transport layer; larger objects use resumable uploads.
    pub max_object_bytes: u64,
    /// Serve without credentials. Only ever appropriate for tests and for a
    /// first run before any token has been minted.
    pub allow_anonymous: bool,
    /// Interval between automatic background scrub passes. Set to None to disable.
    pub scrub_interval: Option<Duration>,
    /// Interval between automatic GC passes. Set to None to disable.
    pub gc_interval: Option<Duration>,
    /// Interval between sweeping idle upload sessions. Set to None to disable.
    pub session_sweep_interval: Option<Duration>,
    /// Interval between automatic journal compaction passes. Set to None to disable.
    pub compaction_interval: Option<Duration>,
    /// Optional TLS configuration. When provided, serves over HTTPS.
    pub tls: Option<TlsConfig>,
    /// Allow browser sessions over plain HTTP on a LAN. TLS always uses Secure cookies.
    pub allow_insecure_cookies: bool,
    /// Optional replication follower configuration. When set, replicates from Primary.
    pub follow: Option<FollowConfig>,
    /// Optional synchronous follower peer configuration. When set, writes await follower ack.
    pub sync_follower: Option<FollowConfig>,
    /// Accept history pushed by a synchronous-replication primary. A receiver
    /// is a replica: clients may read but not write, and only a credential
    /// minted for pushing (`lg token mint --replication-push`) may deliver
    /// records or chunks. Every other node refuses pushed records.
    pub accept_sync_replication: bool,
    /// Optional cryptographic master key for zero-knowledge at-rest encryption.
    pub encryption_key: Option<lg_core::crypto::MasterKey>,
    /// Destination root for verified backup bundles.
    pub backup_root: std::path::PathBuf,
    /// Optional external HTTP embedder configuration for multimodal semantic search.
    pub embedder: Option<search::EmbedderConfig>,
    /// Optional external HTTP face server. Photos are not scanned without it.
    pub faces: Option<faces::FaceConfig>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        DaemonConfig {
            bind: ([127, 0, 0, 1], 7700).into(),
            max_object_bytes: 64 * 1024 * 1024 * 1024,
            allow_anonymous: false,
            scrub_interval: Some(Duration::from_secs(3600)),
            gc_interval: Some(Duration::from_secs(3600)),
            session_sweep_interval: Some(Duration::from_secs(600)),
            compaction_interval: Some(Duration::from_secs(6 * 3600)),
            tls: None,
            allow_insecure_cookies: false,
            follow: None,
            sync_follower: None,
            accept_sync_replication: false,
            encryption_key: None,
            backup_root: std::path::PathBuf::from("backups"),
            embedder: None,
            faces: None,
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    engine: Arc<Mutex<DaemonEngine>>,
    /// Write commits go through here so concurrent ones share an fsync.
    committer: Arc<group::GroupCommitter>,
    reader: lg_core::EngineReader,
    tokens: Arc<RwLock<TokenStore>>,
    config: Arc<DaemonConfig>,
    metrics: Arc<Metrics>,
    cache: Arc<cache::CacheManager>,
    rate_limiter: Arc<RateLimiter>,
    backups: Arc<backup::BackupManager>,
    recovery: Arc<Mutex<RecoverySnapshot>>,
    replication: Arc<replication::ReplicationTracker>,
    /// Client for the synchronous follower, built on first use and reused.
    sync_client: Arc<Mutex<Option<reqwest::Client>>>,
    /// Serializes synchronous replication pushes and caches the follower's
    /// last confirmed `next_lsn` so concurrent commits never race into LsnGap.
    sync_replication_gate: Arc<tokio::sync::Mutex<Option<u64>>>,
    durability: PlatformDurability,
    node_id: NodeId,
    node_id_str: String,
    data_root: std::path::PathBuf,
    started: Instant,
    thumbnail_permits: Arc<tokio::sync::Semaphore>,
    upload_permits: Arc<tokio::sync::Semaphore>,
    search: Arc<search::SearchService>,
    faces: Arc<faces::FaceService>,
    photo_dates: Arc<photo_dates::PhotoDates>,
}

impl AppState {
    pub fn new(mut engine: DaemonEngine, tokens: TokenStore, config: DaemonConfig) -> Self {
        let vault_encrypted = config.encryption_key.is_some();
        if let Some(key) = &config.encryption_key {
            engine.set_crypto(Some(lg_core::crypto::CryptoSuite::new(key.clone())));
        }
        let durability = engine.durability();
        let node_id = engine.node_id();
        let node_id_str = node_id.to_string();
        let data_root = engine.layout().root().to_path_buf();
        let reader = engine.reader();
        let backup_root = config.backup_root.clone();
        let metrics = Arc::new(Metrics::default());
        let cache = Arc::new(cache::CacheManager::new(metrics.clone()));
        let replication = Arc::new(replication::ReplicationTracker::default());
        let search = Arc::new(search::SearchService::new(
            config.embedder.clone(),
            vault_encrypted,
        ));
        if search.encrypted_blocked() {
            tracing::warn!(
                "embedder configured on an encrypted vault; semantic indexing is disabled until --embedder-allow-encrypted is set"
            );
        }
        let faces = Arc::new(faces::FaceService::new(
            config.faces.clone(),
            vault_encrypted,
        ));
        if faces.encrypted_blocked() {
            tracing::warn!(
                "face server configured on an encrypted vault; face scanning is disabled until --faces-allow-encrypted is set"
            );
        }
        // A durable promotion of this node outlives the flags it was started
        // with: following again would splice the old primary's history onto
        // writes this node accepted as primary.
        let promoted_here = engine
            .config(replication::PROMOTED_NODE_KEY)
            .ok()
            .flatten()
            .is_some_and(|node| node == node_id_str);
        if promoted_here {
            if config.follow.is_some() || config.accept_sync_replication {
                tracing::warn!(
                    "this node was promoted to primary; ignoring its replica configuration"
                );
            }
            replication.mark_promoted();
        }
        let engine = Arc::new(Mutex::new(engine));
        AppState {
            committer: Arc::new(group::GroupCommitter::new(engine.clone())),
            engine,
            reader,
            tokens: Arc::new(RwLock::new(tokens)),
            config: Arc::new(config),
            metrics: metrics.clone(),
            cache,
            rate_limiter: Arc::new(RateLimiter::default()),
            backups: Arc::new(backup::BackupManager::new(backup_root, metrics)),
            recovery: Arc::new(Mutex::new(RecoverySnapshot::default())),
            replication,
            sync_client: Arc::new(Mutex::new(None)),
            sync_replication_gate: Arc::new(tokio::sync::Mutex::new(None)),
            durability,
            node_id,
            node_id_str,
            data_root,
            started: Instant::now(),
            thumbnail_permits: Arc::new(tokio::sync::Semaphore::new(4)),
            upload_permits: Arc::new(tokio::sync::Semaphore::new(64)),
            search,
            faces,
            photo_dates: Arc::new(photo_dates::PhotoDates::new(vault_encrypted)),
        }
    }

    pub fn search(&self) -> &Arc<search::SearchService> {
        &self.search
    }

    pub fn faces(&self) -> &Arc<faces::FaceService> {
        &self.faces
    }

    pub fn photo_dates(&self) -> &Arc<photo_dates::PhotoDates> {
        &self.photo_dates
    }

    /// Wake every derived-data indexer after an object commit.
    pub fn notify_indexers(&self) {
        self.search.notify_work();
        self.faces.notify_work();
        self.photo_dates.notify_work();
    }

    pub fn engine(&self) -> Arc<Mutex<DaemonEngine>> {
        self.engine.clone()
    }

    /// The group committer every write path commits through.
    pub fn committer(&self) -> Arc<group::GroupCommitter> {
        self.committer.clone()
    }

    pub fn reader(&self) -> lg_core::EngineReader {
        self.reader.clone()
    }

    pub fn tokens(&self) -> &Arc<RwLock<TokenStore>> {
        &self.tokens
    }

    pub fn metrics(&self) -> &Metrics {
        &self.metrics
    }

    pub fn cache(&self) -> &Arc<cache::CacheManager> {
        &self.cache
    }

    pub fn rate_limiter(&self) -> &RateLimiter {
        &self.rate_limiter
    }

    pub fn backups(&self) -> &Arc<backup::BackupManager> {
        &self.backups
    }

    pub fn replication(&self) -> &Arc<replication::ReplicationTracker> {
        &self.replication
    }

    /// Bounded concurrency limiter for CPU/memory-heavy image thumbnail decodes.
    pub fn thumbnail_permits(&self) -> &Arc<tokio::sync::Semaphore> {
        &self.thumbnail_permits
    }

    /// Bounded concurrency limiter for active streaming upload tasks.
    pub fn upload_permits(&self) -> &Arc<tokio::sync::Semaphore> {
        &self.upload_permits
    }

    /// Single-flight gate and last confirmed follower `next_lsn` for
    /// synchronous replication.
    pub fn sync_replication_gate(&self) -> &Arc<tokio::sync::Mutex<Option<u64>>> {
        &self.sync_replication_gate
    }

    /// The HTTP client for the synchronous follower. Built once: a client per
    /// write would repeat TLS setup and discard its pooled connections.
    pub fn sync_client(&self, cfg: &FollowConfig) -> Result<reqwest::Client, String> {
        let mut slot = self.sync_client.lock();
        if let Some(client) = slot.as_ref() {
            return Ok(client.clone());
        }
        let client = replication::create_replication_client(cfg).map_err(|e| e.to_string())?;
        *slot = Some(client.clone());
        Ok(client)
    }

    /// Whether this node currently replicates from a primary, by pulling or by
    /// receiving pushes, and so must refuse client mutations. A promotion
    /// makes it a primary for the rest of the process and across restarts.
    pub fn is_replica(&self) -> bool {
        (self.config.follow.is_some() || self.config.accept_sync_replication)
            && !self.replication.is_promoted()
    }

    /// The role reported by health, discovery, and diagnostics.
    pub fn role(&self) -> &'static str {
        if self.is_replica() {
            "follower"
        } else {
            "primary"
        }
    }

    /// Record startup recovery details for the shared diagnostics snapshot.
    /// The values are process-local observations; journal replay remains the
    /// authority and the next restart recomputes them.
    pub fn set_recovery(&self, recovery: &lg_core::engine::Recovery) {
        let mut snapshot = self.recovery.lock();
        snapshot.records_applied = recovery.records_applied;
        snapshot.sessions_swept = recovery.sessions_swept;
        snapshot.staging_swept = recovery.staging_swept;
        snapshot.journal_truncated = recovery.journal.truncation.is_some();
        if snapshot.journal_truncated {
            Metrics::incr(&self.metrics.replay_truncations, 1);
        }
        for damage in &recovery.pack_damage {
            tracing::warn!(
                path = %damage.path.display(),
                offset = damage.offset,
                reason = damage.reason,
                "damaged pack region found at open; intact entries around it were indexed"
            );
        }
    }

    pub fn recovery(&self) -> RecoverySnapshot {
        self.recovery.lock().clone()
    }

    pub fn config(&self) -> &DaemonConfig {
        &self.config
    }

    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    pub fn node_id_str(&self) -> &str {
        &self.node_id_str
    }

    pub fn uptime_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    pub fn data_root(&self) -> &std::path::Path {
        &self.data_root
    }

    pub fn durability(&self) -> PlatformDurability {
        self.durability
    }

    /// Authorize a request.
    pub fn authorize(&self, header: Option<&str>) -> Result<(), ApiError> {
        self.principal(header, None).map(|_| ())
    }

    /// Authenticate either a bearer token or the node-local browser session
    /// cookie. The returned principal is the only source of object scope in
    /// the HTTP layer; callers must not trust user-supplied prefixes.
    pub fn principal(
        &self,
        header: Option<&str>,
        cookie: Option<&str>,
    ) -> Result<Principal, ApiError> {
        if self.config.allow_anonymous {
            return Ok(Principal {
                account_id: None,
                username: "anonymous".to_string(),
                role: "admin".to_string(),
                scopes: vec!["*".to_string()],
                must_change_password: false,
            });
        }

        if let Some(value) = header {
            if let Some(presented) = value.strip_prefix("Bearer ") {
                if let Some(principal) = self.tokens.read().principal_for_token(presented.trim()) {
                    return Ok(principal);
                }
                return Err(ApiError::unauthorized("token not recognized"));
            }
        }

        if let Some(session_id) = cookie.and_then(parse_session_cookie) {
            if let Some((principal, _)) = self.tokens.read().session_principal(session_id) {
                return Ok(principal);
            }
        }

        Err(ApiError::unauthorized(
            "a bearer token or authenticated browser session is required",
        ))
    }

    pub fn session(&self, cookie: Option<&str>) -> Option<(Principal, String)> {
        let session_id = cookie.and_then(parse_session_cookie)?;
        self.tokens.read().session_principal(session_id)
    }

    pub fn revoke_session(&self, cookie: Option<&str>) {
        if let Some(session_id) = cookie.and_then(parse_session_cookie) {
            self.tokens.write().remove_session(session_id);
        }
    }

    /// Authorize a replication control-plane request. Ordinary API tokens do
    /// not satisfy this scope, even though they may read normal endpoints.
    pub fn authorize_replication(&self, header: Option<&str>) -> Result<(), ApiError> {
        self.authorize_with(header, true)
    }

    /// Authorize a follower reading history, returning the label of the
    /// credential it presented, which identifies the follower for retention.
    pub fn replication_peer(&self, header: Option<&str>) -> Result<String, ApiError> {
        if self.config.allow_anonymous {
            return Ok("anonymous".to_string());
        }
        let presented = bearer(header)?;
        self.tokens
            .read()
            .verify_replication(presented)
            .map(str::to_string)
            .ok_or_else(|| ApiError::unauthorized("a replication-scoped bearer token is required"))
    }

    /// Authorize a primary delivering records or chunks to this node. Only a
    /// push credential qualifies: a pull credential, such as the one inside a
    /// P2P ticket, grants reading history and never writing it.
    pub fn authorize_replication_push(&self, header: Option<&str>) -> Result<(), ApiError> {
        if self.config.allow_anonymous {
            return Ok(());
        }
        let presented = bearer(header)?;
        if self
            .tokens
            .read()
            .verify_replication_push(presented)
            .is_some()
        {
            Ok(())
        } else {
            Err(ApiError::unauthorized(
                "a replication push credential is required",
            ))
        }
    }

    /// Authorize a blob read for either an ordinary client or a replication
    /// worker. Replication needs to fetch verified payloads before applying
    /// metadata, but its credential must not gain access to mutation routes.
    pub fn authorize_blob_read(&self, header: Option<&str>) -> Result<(), ApiError> {
        if self.config.allow_anonymous {
            return Ok(());
        }
        self.authorize(header)
            .or_else(|_| self.authorize_replication(header))
    }

    fn authorize_with(&self, header: Option<&str>, replication: bool) -> Result<(), ApiError> {
        if self.config.allow_anonymous {
            return Ok(());
        }
        let Some(value) = header else {
            return Err(ApiError::unauthorized("a bearer token is required"));
        };
        let Some(presented) = value.strip_prefix("Bearer ") else {
            return Err(ApiError::unauthorized(
                "authorization must be a bearer token",
            ));
        };
        let tokens = self.tokens.read();
        let recognized = if replication {
            tokens.verify_replication(presented.trim()).is_some()
        } else {
            tokens.verify(presented.trim()).is_some()
        };
        if recognized {
            Ok(())
        } else if replication {
            Err(ApiError::unauthorized(
                "a replication-scoped bearer token is required",
            ))
        } else {
            Err(ApiError::unauthorized("token not recognized"))
        }
    }
}

/// The trimmed secret of a bearer authorization header.
fn bearer(header: Option<&str>) -> Result<&str, ApiError> {
    let Some(value) = header else {
        return Err(ApiError::unauthorized("a bearer token is required"));
    };
    value
        .strip_prefix("Bearer ")
        .map(str::trim)
        .ok_or_else(|| ApiError::unauthorized("authorization must be a bearer token"))
}

fn parse_session_cookie(cookie: &str) -> Option<&str> {
    cookie.split(';').find_map(|part| {
        let (name, value) = part.trim().split_once('=')?;
        (name == "lg_session" && !value.is_empty()).then_some(value)
    })
}

/// Build the router. Separated from `serve` so tests can drive it directly
/// without binding a socket.
pub fn router(state: AppState) -> axum::Router {
    use axum::extract::DefaultBodyLimit;
    use axum::routing::{get, patch, post, put};
    use tower_http::limit::RequestBodyLimitLayer;

    // Bounded conversion at the transport interface; see `max_object_bytes`.
    let max = usize::try_from(state.config.max_object_bytes).unwrap_or(usize::MAX);

    axum::Router::new()
        .route("/", get(routes::dashboard))
        .route("/app", get(routes::web_index))
        .route("/app/", get(routes::web_index))
        .route("/app/app.js", get(routes::web_app))
        .route("/app/app.css", get(routes::web_css))
        .route("/v1/auth/login", post(routes::login))
        .route("/v1/auth/logout", post(routes::logout))
        .route("/v1/auth/password", post(routes::reset_password))
        .route("/v1/auth/me", get(routes::current_user))
        .route(
            "/v1/admin/users",
            get(routes::list_users).post(routes::create_user),
        )
        .route(
            "/v1/admin/users/{username}",
            post(routes::set_user_state).delete(routes::delete_user),
        )
        .route(
            "/v1/admin/users/{username}/password",
            post(routes::reset_user_password),
        )
        .route(
            "/v1/admin/users/{username}/tokens/revoke",
            post(routes::revoke_user_tokens),
        )
        .route("/v1/admin/audit", get(routes::audit))
        .route("/v1/health", get(routes::health))
        .route("/v1/metrics", get(routes::metrics))
        .route("/v1/system/diagnostics", get(routes::diagnostics))
        .route("/v1/replication/records", get(routes::replication_records))
        // Buffered replication bodies need explicit limits: axum's 2 MiB
        // extractor default is smaller than one full chunk.
        .route(
            "/v1/replication/sync-commit",
            post(routes::receive_sync_commit)
                .layer(DefaultBodyLimit::max(routes::SYNC_COMMIT_BODY_LIMIT)),
        )
        .route(
            "/v1/blobs/{hash}",
            get(routes::get_blob)
                .put(routes::put_blob)
                .layer(DefaultBodyLimit::max(routes::REPLICATED_BLOB_BODY_LIMIT)),
        )
        .route("/v1/objects", get(routes::list_objects))
        .route("/v1/search/status", get(routes::search_status))
        .route("/v1/search/reindex", post(routes::search_reindex))
        .route("/v1/faces/status", get(routes::faces_status))
        .route("/v1/faces/rescan", post(routes::faces_rescan))
        .route("/v1/faces/objects/{*name}", get(routes::object_faces))
        .route("/v1/people", get(people::list).post(people::name_face))
        .route(
            "/v1/people/{id}",
            patch(people::rename).delete(people::delete),
        )
        .route("/v1/people/{id}/confirm", post(people::confirm_face))
        .route("/v1/people/{id}/reject", post(people::reject_face))
        .route(
            "/v1/trash",
            get(routes::list_trash).delete(routes::purge_all_trash),
        )
        .route("/v1/trash/restore", post(routes::restore_trash))
        .route("/v1/trash/restore-all", post(routes::restore_all_trash))
        .route("/v1/trash/purge", post(routes::purge_trash))
        .route("/v1/thumbnails/{*name}", get(routes::thumbnail))
        .route(
            "/v1/objects/{*name}",
            put(routes::put_object)
                .get(routes::get_object)
                .head(routes::head_object)
                .delete(routes::delete_object),
        )
        .route("/v1/uploads/sessions", post(routes::create_session))
        .route(
            "/v1/uploads/sessions/{session_id}/chunks/{seq}",
            put(routes::stage_chunk),
        )
        .route(
            "/v1/uploads/sessions/{session_id}",
            get(routes::get_session).delete(routes::abort_session),
        )
        .route(
            "/v1/uploads/sessions/{session_id}/commit",
            post(routes::commit_session),
        )
        .route("/v1/system/compact", post(routes::compact))
        .route("/v1/system/promote", post(routes::promote))
        .route("/v1/system/pack", post(routes::pack_blobs))
        .route("/v1/system/scrub", post(routes::scrub))
        .route("/v1/system/gc", post(routes::gc))
        .route("/v1/system/backups", post(routes::start_backup))
        .route("/v1/system/backups/{job_id}", get(routes::backup_status))
        .route("/drop/{token_id}", get(routes::drop_page))
        .route("/drop/{token_id}/upload", post(routes::drop_upload))
        .route(
            "/v1/drop-tokens",
            get(routes::list_drop_tokens).post(routes::create_drop_token),
        )
        .layer(middleware::from_fn(security_headers))
        .layer(RequestBodyLimitLayer::new(max))
        .with_state(state)
}

/// Apply response protections at the daemon boundary.
///
/// API responses are private by default because they can contain owner-scoped
/// metadata or bytes. A route may opt into a narrower cache policy, such as
/// the private thumbnail cache, by setting `Cache-Control` itself.
async fn security_headers(request: Request, next: Next) -> Response {
    let is_api = request.uri().path() == "/v1" || request.uri().path().starts_with("/v1/");
    let mut response = next.run(request).await;
    let headers = response.headers_mut();

    insert_header_if_absent(headers, "x-content-type-options", "nosniff");
    insert_header_if_absent(headers, "referrer-policy", "no-referrer");
    insert_header_if_absent(
        headers,
        "permissions-policy",
        "camera=(), geolocation=(), microphone=()",
    );
    insert_header_if_absent(headers, "x-frame-options", "DENY");
    insert_header_if_absent(headers, "x-robots-tag", "noindex, nofollow, noarchive");
    if is_api {
        insert_header_if_absent(headers, "cache-control", "private, no-store");
    }

    response
}

fn insert_header_if_absent(headers: &mut HeaderMap, name: &'static str, value: &'static str) {
    if !headers.contains_key(name) {
        headers.insert(name, HeaderValue::from_static(value));
    }
}

/// Bind and serve until the process is asked to stop.
pub async fn serve(state: AppState) -> std::io::Result<()> {
    let bind = state.config.bind;
    if state.config.allow_anonymous && !bind.ip().is_loopback() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "anonymous mode is restricted to a loopback bind; use authentication for public or LAN listeners",
        ));
    }
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let local = listener.local_addr()?;
    tracing::info!(endpoint = %format!("http://{local}"), node = %state.node_id(), "serving");
    if state.config.tls.is_none()
        && !state.config.allow_insecure_cookies
        && !local.ip().is_loopback()
    {
        // Browsers drop a Secure cookie set over plain HTTP from a non-local
        // address, so dashboard sign-in would appear to succeed and then fail.
        tracing::warn!(
            bind = %local,
            "browser sign-in needs HTTPS on this address: session cookies are Secure. \
             Serve with TLS, put an HTTPS proxy in front, or pass \
             --allow-insecure-cookies on a trusted LAN"
        );
    }

    let (shutdown_tx, mut shutdown_rx1) = tokio::sync::broadcast::channel::<()>(1);
    let mut shutdown_rx2 = shutdown_tx.subscribe();
    let mut shutdown_rx3 = shutdown_tx.subscribe();
    let mut shutdown_rx_comp = shutdown_tx.subscribe();
    let shutdown_rx_rep = shutdown_tx.subscribe();
    let shutdown_rx_disc = shutdown_tx.subscribe();

    // Background LAN Discovery Responder
    let proto = if state.config.tls.is_some() {
        "https"
    } else {
        "http"
    };
    let node_info = crate::discovery::DiscoveredNode {
        node_id: state.node_id().to_string(),
        endpoint: format!("{proto}://{local}"),
        role: state.role().to_string(),
        tls: state.config.tls.is_some(),
    };
    tokio::spawn(async move {
        crate::discovery::run_discovery_responder(node_info, shutdown_rx_disc).await;
    });

    // Background Replication Worker (Follower mode)
    if let Some(follow_cfg) = state
        .config
        .follow
        .clone()
        .filter(|_| !state.replication().is_promoted())
    {
        let state_rep = state.clone();
        tokio::spawn(async move {
            crate::replication::run_replication_loop(state_rep, follow_cfg, shutdown_rx_rep).await;
        });
    }

    // Background Scrubber Worker
    if let Some(interval) = state.config.scrub_interval {
        let state_worker = state.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let engine = state_worker.engine();
                        let res = tokio::task::spawn_blocking(move || {
                            let scrubber = engine.lock().scrubber();
                            scrubber.run().map_err(|e| e.to_string())
                        }).await;
                        match res {
                            Ok(Ok(report)) => {
                                state_worker.cache().store_last_scrub(report.clone());
                                if report.is_clean() {
                                    tracing::debug!(blobs = report.blobs_checked, "periodic scrub: clean");
                                } else {
                                    tracing::error!(corrupt = ?report.corrupt, strays = ?report.strays, "periodic scrub: damaged blobs found");
                                    // Automatic Peer Self-Healing
                                    if let Some(follow_cfg) = state_worker.config.follow.as_ref().filter(|_| state_worker.is_replica()) {
                                        if let Ok(c) = crate::replication::create_replication_client(follow_cfg) {
                                            for corrupt_hash in &report.corrupt {
                                                let blob_url = format!("{}/v1/blobs/{}", follow_cfg.primary_url.trim_end_matches('/'), corrupt_hash.to_hex());
                                                let mut req = c.get(&blob_url);
                                                if let Some(token) = &follow_cfg.token {
                                                    req = req.header("Authorization", format!("Bearer {token}"));
                                                }
                                                if let Ok(resp) = req.send().await {
                                                    if resp.status().is_success() {
                                                        if let Ok(bytes) = resp.bytes().await {
                                                            let eng = state_worker.engine();
                                                            let hash = *corrupt_hash;
                                                            let _ = tokio::task::spawn_blocking(move || {
                                                                let mut g = eng.lock();
                                                                if let Ok(()) = g.repair_blob(&hash, &bytes) {
                                                                    tracing::info!(hash = %hash.to_hex(), "self-healing: successfully repaired damaged blob from peer!");
                                                                }
                                                            }).await;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            Ok(Err(e)) => tracing::warn!("periodic scrub error: {e}"),
                            Err(e) => tracing::warn!("periodic scrub task panicked: {e}"),
                        }
                    }
                    _ = shutdown_rx1.recv() => break,
                }
            }
        });
    }

    // Background GC Worker
    if let Some(interval) = state.config.gc_interval {
        let state_worker = state.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        if state_worker.backups().is_active() || state_worker.is_replica() {
                            continue;
                        }
                        let engine = state_worker.engine();
                        let res = tokio::task::spawn_blocking(move || {
                            let mut guard = engine.lock();
                            let now = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis() as u64;
                            let purge_lsn = guard.purge_expired_with_lsn(now).map_err(|e| e.to_string())?;
                            // A backup that started after the check above
                            // holds collection off; the next tick retries.
                            let stats = match guard.collect_garbage(now) {
                                Ok(stats) => stats,
                                Err(lg_core::Error::MaintenanceHeld { .. }) => Default::default(),
                                Err(e) => return Err(e.to_string()),
                            };
                            Ok::<_, String>((purge_lsn, stats))
                        }).await;
                        match res {
                            Ok(Ok((purge_lsn, stats))) => {
                                if let Some(lsn) = purge_lsn {
                                    if let Err(error) = routes::push_sync_replication(&state_worker, lsn).await {
                                        tracing::warn!(?error, "periodic trash purge replication failed");
                                    }
                                }
                                if stats.chunks_claimed > 0 || stats.blobs_removed > 0 {
                                    tracing::info!(claimed = stats.chunks_claimed, removed = stats.blobs_removed, "periodic gc: reclaimed space");
                                }
                            }
                            Ok(Err(e)) => tracing::warn!("periodic gc error: {e}"),
                            Err(e) => tracing::warn!("periodic gc task panicked: {e}"),
                        }
                    }
                    _ = shutdown_rx2.recv() => break,
                }
            }
        });
    }

    // Background Session Sweeper
    if let Some(interval) = state.config.session_sweep_interval {
        let state_worker = state.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let engine = state_worker.engine();
                        let res = tokio::task::spawn_blocking(move || {
                            let mut guard = engine.lock();
                            let now = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis() as u64;
                            guard.sweep_staging(now).map_err(|e| e.to_string())
                        }).await;
                        if let Ok(Ok((sessions, staging))) = res {
                            if sessions > 0 || staging > 0 {
                                tracing::info!(sessions, staging, "periodic session sweep: cleared stale sessions");
                            }
                        }
                    }
                    _ = shutdown_rx3.recv() => break,
                }
            }
        });
    }

    // Background Compaction Worker (primary only; a promoted replica starts
    // compacting from its promotion on)
    if let Some(interval) = state.config.compaction_interval {
        {
            let state_worker = state.clone();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                ticker.tick().await;
                loop {
                    tokio::select! {
                        _ = ticker.tick() => {
                            if state_worker.backups().is_active() || state_worker.is_replica() {
                                continue;
                            }
                            let engine = state_worker.engine();
                            let follower_lsn = state_worker.replication().slowest_follower_lsn();
                            let res = tokio::task::spawn_blocking(move || {
                                let mut guard = engine.lock();
                                let checkpoint_lsn = guard.index().checkpoint_lsn().unwrap_or(None);
                                // DESIGN.md "Compaction and retention": keep what the
                                // slowest follower and the checkpoint need, and never
                                // less than the newest 24 hours or 1 GiB.
                                guard.compact_with_policy(lg_core::engine::RetentionPolicy {
                                    older_than_ms: crate::replication::RETENTION_MIN_AGE.as_millis() as u64,
                                    floor_lsn: crate::replication::retention_floor(checkpoint_lsn, follower_lsn),
                                    retain_newest_bytes: crate::replication::RETENTION_MIN_BYTES,
                                })
                            }).await;
                            match res {
                                Ok(Err(lg_core::Error::MaintenanceHeld { .. })) => {
                                    tracing::debug!("periodic compaction deferred by a running backup");
                                }
                                Ok(Ok(stats)) => {
                                    if stats.segments_compacted > 0 {
                                        tracing::info!(
                                            compacted = stats.segments_compacted,
                                            copied = stats.records_copied,
                                            reclaimed = stats.bytes_reclaimed,
                                            "periodic compaction: reclaimed segments"
                                        );
                                    }
                                }
                                Ok(Err(e)) => tracing::warn!("periodic compaction error: {e}"),
                                Err(e) => tracing::warn!("periodic compaction task panicked: {e}"),
                            }
                        }
                        _ = shutdown_rx_comp.recv() => break,
                    }
                }
            });
        }
    }

    // Background Semantic Search Indexer (derived index only; never blocks writes)
    if state.search().is_active() {
        let state_worker = state.clone();
        let mut shutdown_rx_search = shutdown_tx.subscribe();
        let notify = state.search().notifier();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(30));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = notify.notified() => {}
                    _ = ticker.tick() => {}
                    _ = shutdown_rx_search.recv() => break,
                }
                let search = state_worker.search();
                match search
                    .index_pending_batch(&state_worker, retry::BATCH, Some(retry::BATCH_TIME))
                    .await
                {
                    Ok(progress) => {
                        tracing::debug!(indexed = progress.done, "semantic indexer batch done");
                        if progress.more {
                            search.notify_work();
                        }
                    }
                    Err(err) => {
                        tracing::debug!(error = %err, "semantic indexer deferred batch");
                    }
                }
            }
        });
    }

    // Background face scanner (derived index only; never blocks writes)
    if state.faces().is_active() {
        let state_worker = state.clone();
        let mut shutdown_rx_faces = shutdown_tx.subscribe();
        let notify = state.faces().notifier();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(30));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = notify.notified() => {}
                    _ = ticker.tick() => {}
                    _ = shutdown_rx_faces.recv() => break,
                }
                let faces = state_worker.faces();
                match faces
                    .scan_pending_batch(&state_worker, retry::BATCH, Some(retry::BATCH_TIME))
                    .await
                {
                    Ok(progress) if progress.more => faces.notify_work(),
                    Ok(_) => {}
                    Err(error) => tracing::debug!(%error, "face scanner deferred batch"),
                }
            }
        });
    }

    // Background photo date reader (derived index only; never blocks writes)
    if state.photo_dates().is_active() {
        let state_worker = state.clone();
        let mut shutdown_rx_dates = shutdown_tx.subscribe();
        let notify = state.photo_dates().notifier();
        tokio::spawn(async move {
            let mut poll = tokio::time::interval(photo_dates::POLL);
            poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut recheck = tokio::time::interval(photo_dates::RECHECK);
            recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = notify.notified() => {}
                    _ = poll.tick() => {}
                    _ = recheck.tick() => state_worker.photo_dates().recheck_all(),
                    _ = shutdown_rx_dates.recv() => break,
                }
                let state = state_worker.clone();
                let pass = tokio::task::spawn_blocking(move || {
                    state.photo_dates().read_pending(
                        &state,
                        photo_dates::PASS_LIMIT,
                        Some(photo_dates::PASS_TIME),
                    )
                });
                match pass.await {
                    Ok(Ok(progress)) if progress.more => state_worker.photo_dates().notify_work(),
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => tracing::debug!(%error, "photo date reader deferred batch"),
                    Err(error) => tracing::warn!(%error, "photo date task failed"),
                }
                tokio::select! {
                    _ = tokio::time::sleep(photo_dates::PASS_PAUSE) => {}
                    _ = shutdown_rx_dates.recv() => break,
                }
            }
        });
    }

    // Face vectors must not outlive their photo. This runs on replicas too, and
    // when no face server is configured, because old rows may still exist.
    if let Some(interval) = state.config.gc_interval {
        let state_worker = state.clone();
        let mut shutdown_rx_prune = shutdown_tx.subscribe();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = ticker.tick() => {}
                    _ = shutdown_rx_prune.recv() => break,
                }
                let state = state_worker.clone();
                match tokio::task::spawn_blocking(move || faces::prune(&state)).await {
                    Ok(Ok(0)) => {}
                    Ok(Ok(photos)) => tracing::info!(photos, "pruned faces of removed photos"),
                    Ok(Err(error)) => tracing::warn!(%error, "face pruning failed"),
                    Err(error) => tracing::warn!(%error, "face pruning task failed"),
                }
                let state = state_worker.clone();
                match tokio::task::spawn_blocking(move || photo_dates::prune(&state)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::warn!(%error, "photo date pruning failed"),
                    Err(error) => tracing::warn!(%error, "photo date pruning task failed"),
                }
            }
        });
    }

    let mut shutdown_rx_main = shutdown_tx.subscribe();
    let shutdown_tx_signal = shutdown_tx.clone();
    let shutdown_future = async move {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("shutdown requested");
        let _ = shutdown_tx_signal.send(());
    };

    if let Some(tls_cfg) = &state.config.tls {
        let server_config = tls::load_server_config(&tls_cfg.cert_path, &tls_cfg.key_path)?;
        let acceptor = tokio_rustls::TlsAcceptor::from(server_config);
        let app = router(state.clone());
        let conn_limit = Arc::new(tokio::sync::Semaphore::new(1024));
        let graceful = hyper_util::server::graceful::GracefulShutdown::new();

        tokio::pin!(shutdown_future);

        tracing::info!(endpoint = %format!("https://{local}"), node = %state.node_id(), "serving HTTPS");

        loop {
            tokio::select! {
                res = listener.accept() => {
                    let (stream, _remote_addr) = match res {
                        Ok(pair) => pair,
                        Err(e) => {
                            tracing::warn!("accept error: {e}");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            continue;
                        }
                    };
                    let _ = stream.set_nodelay(true);
                    let permit = match conn_limit.clone().acquire_owned().await {
                        Ok(permit) => permit,
                        Err(_) => break,
                    };
                    let acceptor = acceptor.clone();
                    let app = app.clone();
                    let watcher = graceful.watcher();
                    tokio::spawn(async move {
                        let _permit = permit;
                        match tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await {
                            Ok(Ok(tls_stream)) => {
                                let io = hyper_util::rt::TokioIo::new(tls_stream);
                                let service = hyper_util::service::TowerToHyperService::new(app);
                                let mut builder = hyper_util::server::conn::auto::Builder::new(
                                    hyper_util::rt::TokioExecutor::new(),
                                );
                                builder
                                    .http1()
                                    .timer(hyper_util::rt::TokioTimer::new())
                                    .header_read_timeout(Duration::from_secs(30));
                                builder
                                    .http2()
                                    .timer(hyper_util::rt::TokioTimer::new())
                                    .adaptive_window(true)
                                    .keep_alive_interval(Some(Duration::from_secs(30)))
                                    .keep_alive_timeout(Duration::from_secs(20));
                                let conn = builder.serve_connection_with_upgrades(io, service);
                                if let Err(e) = watcher.watch(conn).await {
                                    tracing::debug!("tls connection error: {e}");
                                }
                            }
                            Ok(Err(e)) => {
                                tracing::debug!("tls handshake error: {e}");
                            }
                            Err(_) => {
                                tracing::debug!("tls handshake timed out");
                            }
                        }
                    });
                }
                _ = &mut shutdown_future => break,
                _ = shutdown_rx_main.recv() => break,
            }
        }
        tokio::select! {
            _ = graceful.shutdown() => {}
            _ = tokio::time::sleep(Duration::from_secs(30)) => {
                tracing::warn!("TLS graceful shutdown timed out after 30s");
            }
        }
        Ok(())
    } else {
        tracing::info!(endpoint = %format!("http://{local}"), node = %state.node_id(), "serving HTTP");
        axum::serve(listener, router(state))
            .with_graceful_shutdown(shutdown_future)
            .await
    }
}
