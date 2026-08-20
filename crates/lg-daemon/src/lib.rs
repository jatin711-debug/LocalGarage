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
pub mod body;
pub mod discovery;
pub mod drop_ui;
pub mod metrics;
pub mod nat;
pub mod p2p;
pub mod replication;
pub mod routes;
pub mod tls;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Mutex, RwLock};

use lg_core::chunk::FixedChunker;
use lg_core::durability::PlatformDurability;
use lg_core::engine::Engine;
use lg_core::NodeId;

use crate::api_error::ApiError;
use crate::auth::TokenStore;
use crate::metrics::Metrics;
use crate::replication::FollowConfig;
use crate::tls::TlsConfig;

pub type DaemonEngine = Engine<PlatformDurability, FixedChunker>;

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub bind: SocketAddr,
    /// Largest object body accepted. Not a quota; a guard against a runaway
    /// client filling the volume in one request.
    pub max_object_bytes: usize,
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
    /// Optional replication follower configuration. When set, replicates from Primary.
    pub follow: Option<FollowConfig>,
    /// Optional synchronous follower peer configuration. When set, writes await follower ack.
    pub sync_follower: Option<FollowConfig>,
    /// Optional cryptographic master key for zero-knowledge at-rest encryption.
    pub encryption_key: Option<lg_core::crypto::MasterKey>,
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
            follow: None,
            sync_follower: None,
            encryption_key: None,
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    engine: Arc<Mutex<DaemonEngine>>,
    reader: lg_core::EngineReader,
    tokens: Arc<RwLock<TokenStore>>,
    config: Arc<DaemonConfig>,
    metrics: Arc<Metrics>,
    node_id: NodeId,
    started: Instant,
}

impl AppState {
    pub fn new(mut engine: DaemonEngine, tokens: TokenStore, config: DaemonConfig) -> Self {
        if let Some(key) = &config.encryption_key {
            engine.set_crypto(Some(lg_core::crypto::CryptoSuite::new(key.clone())));
        }
        let node_id = engine.node_id();
        let reader = engine.reader();
        AppState {
            engine: Arc::new(Mutex::new(engine)),
            reader,
            tokens: Arc::new(RwLock::new(tokens)),
            config: Arc::new(config),
            metrics: Arc::new(Metrics::default()),
            node_id,
            started: Instant::now(),
        }
    }

    pub fn engine(&self) -> Arc<Mutex<DaemonEngine>> {
        self.engine.clone()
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

    pub fn config(&self) -> &DaemonConfig {
        &self.config
    }

    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    pub fn uptime_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    /// Authorize a request.
    pub fn authorize(&self, header: Option<&str>) -> Result<(), ApiError> {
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
        match self.tokens.read().verify(presented.trim()) {
            Some(_) => Ok(()),
            None => Err(ApiError::unauthorized("token not recognized")),
        }
    }
}

/// Build the router. Separated from `serve` so tests can drive it directly
/// without binding a socket.
pub fn router(state: AppState) -> axum::Router {
    use axum::routing::{get, post, put};
    use tower_http::limit::RequestBodyLimitLayer;

    let max = state.config.max_object_bytes;

    axum::Router::new()
        .route("/", get(routes::dashboard))
        .route("/v1/health", get(routes::health))
        .route("/v1/metrics", get(routes::metrics))
        .route("/v1/replication/records", get(routes::replication_records))
        .route(
            "/v1/replication/sync-commit",
            post(routes::receive_sync_commit),
        )
        .route(
            "/v1/blobs/{hash}",
            get(routes::get_blob).put(routes::put_blob),
        )
        .route("/v1/objects", get(routes::list_objects))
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
        .route("/drop/{token_id}", get(routes::drop_page))
        .route("/drop/{token_id}/upload", post(routes::drop_upload))
        .route(
            "/v1/drop-tokens",
            get(routes::list_drop_tokens).post(routes::create_drop_token),
        )
        .layer(RequestBodyLimitLayer::new(max))
        .with_state(state)
}

/// Bind and serve until the process is asked to stop.
pub async fn serve(state: AppState) -> std::io::Result<()> {
    let bind = state.config.bind;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let local = listener.local_addr()?;
    tracing::info!(endpoint = %format!("http://{local}"), node = %state.node_id(), "serving");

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
        role: if state.config.follow.is_some() {
            "follower".to_string()
        } else {
            "primary".to_string()
        },
        tls: state.config.tls.is_some(),
    };
    tokio::spawn(async move {
        crate::discovery::run_discovery_responder(node_info, shutdown_rx_disc).await;
    });

    // Background Replication Worker (Follower mode)
    if let Some(follow_cfg) = state.config.follow.clone() {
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
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let engine = state_worker.engine();
                        let res = tokio::task::spawn_blocking(move || {
                            let guard = engine.lock();
                            guard.scrub().map_err(|e| e.to_string())
                        }).await;
                        match res {
                            Ok(Ok(report)) => {
                                if report.is_clean() {
                                    tracing::debug!(blobs = report.blobs_checked, "periodic scrub: clean");
                                } else {
                                    tracing::error!(corrupt = ?report.corrupt, strays = ?report.strays, "periodic scrub: damaged blobs found");
                                    // Automatic Peer Self-Healing
                                    if let Some(follow_cfg) = &state_worker.config.follow {
                                        for corrupt_hash in &report.corrupt {
                                            let client = crate::replication::create_replication_client(follow_cfg);
                                            if let Ok(c) = client {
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
                            guard.collect_garbage(now).map_err(|e| e.to_string())
                        }).await;
                        match res {
                            Ok(Ok(stats)) => {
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

    // Background Compaction Worker (Primary mode)
    if let Some(interval) = state.config.compaction_interval {
        if state.config.follow.is_none() {
            let state_worker = state.clone();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(interval);
                ticker.tick().await;
                loop {
                    tokio::select! {
                        _ = ticker.tick() => {
                            let engine = state_worker.engine();
                            let res = tokio::task::spawn_blocking(move || {
                                let mut guard = engine.lock();
                                let older_than_ms = 86_400_000; // 24 hours
                                let checkpoint_lsn = guard.index().checkpoint_lsn().unwrap_or(None);
                                guard.compact_with_retention(older_than_ms, checkpoint_lsn).map_err(|e| e.to_string())
                            }).await;
                            match res {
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

        tokio::pin!(shutdown_future);

        tracing::info!(endpoint = %format!("https://{local}"), node = %state.node_id(), "serving HTTPS");

        loop {
            tokio::select! {
                res = listener.accept() => {
                    let (stream, _remote_addr) = match res {
                        Ok(pair) => pair,
                        Err(e) => {
                            tracing::warn!("accept error: {e}");
                            continue;
                        }
                    };
                    let acceptor = acceptor.clone();
                    let app = app.clone();
                    tokio::spawn(async move {
                        match acceptor.accept(stream).await {
                            Ok(tls_stream) => {
                                let io = hyper_util::rt::TokioIo::new(tls_stream);
                                let service = hyper_util::service::TowerToHyperService::new(app);
                                if let Err(e) = hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new())
                                    .serve_connection_with_upgrades(io, service)
                                    .await
                                {
                                    tracing::debug!("tls connection error: {e}");
                                }
                            }
                            Err(e) => {
                                tracing::debug!("tls handshake error: {e}");
                            }
                        }
                    });
                }
                _ = &mut shutdown_future => break,
                _ = shutdown_rx_main.recv() => break,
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
