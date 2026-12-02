//! Primary -> Follower Journal Replication & Chunk Pulling Worker.
//!
//! Follower connects to the primary endpoint, streams records starting from the local
//! next LSN, pulls missing chunk payloads directly by BLAKE3 hash into the local blob store,
//! and applies records in deterministic lockstep to its local journal and index.db.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use lg_core::journal::{Body, Record};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tracing::{error, info, warn};

use crate::AppState;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FollowConfig {
    pub primary_url: String,
    pub token: Option<String>,
    pub insecure: bool,
    pub ca_cert: Option<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ReplicatedRecordDto {
    pub lsn: u64,
    pub kind: u8,
    pub payload_base64: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ReplicationResponse {
    pub requested_lsn: u64,
    pub first_lsn: Option<u64>,
    pub ending_lsn: Option<u64>,
    pub continuation_lsn: u64,
    pub history_floor_lsn: u64,
    pub resync_required: bool,
    pub records: Vec<ReplicatedRecordDto>,
    pub has_more: bool,
    /// The primary's next LSN when it answered. Absent from older primaries.
    #[serde(default)]
    pub source_next_lsn: Option<u64>,
}

pub fn create_replication_client(
    cfg: &FollowConfig,
) -> Result<reqwest::Client, Box<dyn std::error::Error + Send + Sync>> {
    let mut builder = reqwest::Client::builder();

    if let Some(ca) = &cfg.ca_cert {
        let pem = std::fs::read(ca)?;
        let cert = reqwest::Certificate::from_pem(&pem)?;
        builder = builder.add_root_certificate(cert);
    } else if cfg.insecure {
        builder = builder.danger_accept_invalid_certs(true);
    }

    Ok(builder.build()?)
}

/// Build a client for a P2P ticket. The ticket is an explicit trust decision:
/// the endpoint must be HTTPS and the leaf certificate must hash to the
/// advertised SHA-256 fingerprint. Rustls still verifies the TLS handshake
/// signatures using its ring provider.
pub fn create_pinned_replication_client(
    cfg: &FollowConfig,
    fingerprint: &str,
) -> Result<reqwest::Client, Box<dyn std::error::Error + Send + Sync>> {
    if !cfg.primary_url.starts_with("https://") {
        return Err("P2P replication tickets require an HTTPS endpoint".into());
    }
    let expected = parse_fingerprint(fingerprint)?;
    let provider = rustls::crypto::ring::default_provider();
    let verifier = FingerprintVerifier {
        expected,
        algorithms: provider.signature_verification_algorithms,
    };
    let tls_config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();

    let builder = reqwest::Client::builder().use_preconfigured_tls(tls_config);
    if let Some(ca) = &cfg.ca_cert {
        // A pinned verifier is authoritative; accepting a CA here would make
        // the ticket fingerprint advisory rather than a pin.
        return Err(format!("CA certificate {ca:?} cannot be combined with a P2P pin").into());
    }
    Ok(builder.build()?)
}

#[derive(Debug)]
struct FingerprintVerifier {
    expected: [u8; 32],
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl rustls::client::danger::ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls_pki_types::CertificateDer<'_>,
        _intermediates: &[rustls_pki_types::CertificateDer<'_>],
        _server_name: &rustls_pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls_pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let actual = ring::digest::digest(&ring::digest::SHA256, end_entity.as_ref());
        if actual.as_ref() != self.expected {
            return Err(rustls::Error::General(
                "P2P certificate fingerprint does not match the ticket".to_string(),
            ));
        }
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls_pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls_pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn parse_fingerprint(value: &str) -> Result<[u8; 32], Box<dyn std::error::Error + Send + Sync>> {
    let clean = value
        .strip_prefix("SHA256:")
        .unwrap_or(value)
        .replace([':', ' '], "")
        .to_ascii_lowercase();
    if clean.len() != 64 {
        return Err("certificate fingerprint must contain 32 SHA-256 bytes".into());
    }
    let mut out = [0u8; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&clean[index * 2..index * 2 + 2], 16)?;
    }
    Ok(out)
}

/// Config key naming the node a promotion was recorded for. Role records are
/// ordinary journal history and replicate like everything else, so only a
/// promotion naming this node's own identity changes how it starts.
pub const PROMOTED_NODE_KEY: &str = "replication.promoted_node";

/// A follower not heard from for this long no longer holds back journal
/// compaction. Without an expiry, one decommissioned follower would pin the
/// journal forever.
pub const FOLLOWER_ACK_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// History periodic compaction always keeps, whatever followers report: the
/// newest 24 hours and the newest 1 GiB, whichever covers more. A follower
/// this node has not heard from since it started can still catch up within it.
pub const RETENTION_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);
pub const RETENTION_MIN_BYTES: u64 = 1024 * 1024 * 1024;

/// What the follower worker is doing, for diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowerState {
    /// Not yet in contact with the primary.
    #[default]
    Starting,
    /// Applying history, or caught up and polling.
    Streaming,
    /// A transient failure; retrying from the durable position.
    Retrying,
    /// The primary no longer retains the history this node needs next.
    ResyncRequired,
    /// Stopped on a protocol violation or a local failure.
    Stopped,
    /// This node was promoted; replicated history is no longer applied.
    Promoted,
}

/// The follower worker's last observed state.
#[derive(Debug, Clone, Default, Serialize)]
pub struct FollowerStatus {
    pub state: FollowerState,
    /// The primary's next LSN as of the last successful poll.
    pub source_next_lsn: Option<u64>,
    /// This node's next LSN after the last record it applied.
    pub applied_next_lsn: Option<u64>,
    pub last_contact_unix_ms: Option<u64>,
    pub last_error: Option<String>,
}

/// This node's runtime replication role and what it has observed of its
/// peers. Everything here is a process-local observation except promotion,
/// which mirrors a durable record and is restored at startup.
#[derive(Debug, Default)]
pub struct ReplicationTracker {
    promoted: AtomicBool,
    /// Next LSN each follower asked for, keyed by its credential label, and
    /// when. A follower asking for LSN `n` holds everything before it.
    acks: parking_lot::Mutex<HashMap<String, (u64, Instant)>>,
    follower: parking_lot::Mutex<FollowerStatus>,
}

impl ReplicationTracker {
    pub fn is_promoted(&self) -> bool {
        self.promoted.load(Ordering::Acquire)
    }

    /// Stop applying replicated history. Call with the engine held, after the
    /// promotion is durable: replicated records are applied under the engine
    /// and check this first, so none lands after the role changed.
    pub fn mark_promoted(&self) {
        self.promoted.store(true, Ordering::Release);
        self.follower.lock().state = FollowerState::Promoted;
    }

    pub fn record_ack(&self, follower: &str, next_lsn: u64) {
        self.acks
            .lock()
            .insert(follower.to_string(), (next_lsn, Instant::now()));
    }

    /// The lowest position a follower seen within [`FOLLOWER_ACK_TTL`] still
    /// needs, if any.
    pub fn slowest_follower_lsn(&self) -> Option<u64> {
        let mut acks = self.acks.lock();
        acks.retain(|_, (_, seen)| seen.elapsed() < FOLLOWER_ACK_TTL);
        acks.values().map(|(lsn, _)| *lsn).min()
    }

    pub fn follower_status(&self) -> FollowerStatus {
        self.follower.lock().clone()
    }

    fn update_follower(&self, update: impl FnOnce(&mut FollowerStatus)) {
        update(&mut self.follower.lock());
    }

    fn note_failure(&self, state: FollowerState, error: impl Into<String>) {
        self.update_follower(|status| {
            if status.state != FollowerState::Promoted {
                status.state = state;
            }
            status.last_error = Some(error.into());
        });
    }
}

/// The lowest LSN compaction must retain for replication: the older of the
/// latest checkpoint and the slowest recent follower, whichever are known.
pub fn retention_floor(checkpoint_lsn: Option<u64>, follower_lsn: Option<u64>) -> Option<u64> {
    match (checkpoint_lsn, follower_lsn) {
        (Some(checkpoint), Some(follower)) => Some(checkpoint.min(follower)),
        (checkpoint, follower) => checkpoint.or(follower),
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Run engine work on the blocking pool: the engine lock can be held for a
/// long time by maintenance, and waiting on it must not stall the executor.
/// `None` means the closure panicked.
async fn with_engine<T, F>(state: &AppState, work: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce(&mut crate::DaemonEngine) -> T + Send + 'static,
{
    let engine = state.engine();
    tokio::task::spawn_blocking(move || work(&mut engine.lock()))
        .await
        .ok()
}

pub async fn run_replication_loop(
    state: AppState,
    cfg: FollowConfig,
    mut shutdown: broadcast::Receiver<()>,
) {
    let tracker = state.replication().clone();
    let client = match create_replication_client(&cfg) {
        Ok(c) => c,
        Err(e) => {
            error!(error = %e, "failed to build replication HTTP client; replication aborted");
            tracker.note_failure(
                FollowerState::Stopped,
                format!("cannot build replication client: {e}"),
            );
            return;
        }
    };

    let primary_base = cfg.primary_url.trim_end_matches('/').to_string();
    info!(primary = %primary_base, "starting follower replication worker");

    // Transient failures pulling a chunk back off and retry from the follower's
    // durable position; only protocol violations and divergence stop the loop.
    let mut retry_delay = MIN_RETRY_DELAY;

    'replication: loop {
        tokio::select! {
            _ = shutdown.recv() => {
                info!("replication worker shutting down");
                break;
            }
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        if tracker.is_promoted() {
            info!("node was promoted; follower replication stopped");
            break;
        }

        let Some(local_lsn) = with_engine(&state, |guard| guard.next_lsn()).await else {
            tracker.note_failure(FollowerState::Stopped, "engine task panicked");
            break;
        };

        // 1. Fetch records batch from primary
        let url = format!("{primary_base}/v1/replication/records?from_lsn={local_lsn}&limit=50");
        let mut req = client.get(&url);
        if let Some(token) = &cfg.token {
            req = req.header("Authorization", format!("Bearer {token}"));
        }

        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                warn!(error = %e, "replication request to primary failed; retrying");
                tracker.note_failure(FollowerState::Retrying, format!("primary unreachable: {e}"));
                tokio::select! {
                    _ = shutdown.recv() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            }
        };

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            if status == reqwest::StatusCode::CONFLICT {
                error!(status = %status, body = %body, "primary requires a full replication resync");
                tracker.note_failure(FollowerState::ResyncRequired, body);
                break 'replication;
            }
            warn!(status = %status, body = %body, "primary refused replication request; retrying in 2s");
            tracker.note_failure(
                FollowerState::Retrying,
                format!("primary answered HTTP {status}"),
            );
            tokio::select! {
                _ = shutdown.recv() => break,
                _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
            }
        }

        let batch: ReplicationResponse = match resp.json().await {
            Ok(b) => b,
            Err(e) => {
                error!(error = %e, "failed to decode replication response from primary");
                tracker.note_failure(
                    FollowerState::Retrying,
                    format!("undecodable replication response: {e}"),
                );
                if !pause(&mut shutdown, &mut retry_delay).await {
                    break 'replication;
                }
                continue;
            }
        };

        if batch.resync_required {
            error!(
                requested = local_lsn,
                floor = batch.history_floor_lsn,
                "replication history is below the retained floor"
            );
            tracker.note_failure(
                FollowerState::ResyncRequired,
                format!(
                    "next lsn {local_lsn} is below the primary's retained floor {}",
                    batch.history_floor_lsn
                ),
            );
            break 'replication;
        }
        if batch.requested_lsn != local_lsn {
            error!(
                requested = local_lsn,
                returned_for = batch.requested_lsn,
                "replication response does not match request"
            );
            tracker.note_failure(
                FollowerState::Stopped,
                "replication response does not match request",
            );
            break 'replication;
        }

        tracker.update_follower(|status| {
            if status.state != FollowerState::Promoted {
                status.state = FollowerState::Streaming;
            }
            status.source_next_lsn = batch.source_next_lsn;
            status.applied_next_lsn = Some(local_lsn);
            status.last_contact_unix_ms = Some(now_unix_ms());
        });

        if batch.records.is_empty() {
            if batch.continuation_lsn != local_lsn || batch.ending_lsn.is_some() || batch.has_more {
                error!(
                    local_lsn,
                    continuation = batch.continuation_lsn,
                    "empty replication response hides a journal gap"
                );
                tracker.note_failure(
                    FollowerState::Stopped,
                    "empty replication response hides a journal gap",
                );
                break 'replication;
            }
            tokio::select! {
                _ = shutdown.recv() => break,
                _ = tokio::time::sleep(Duration::from_millis(250)) => continue,
            }
        }

        let mut decoded = Vec::with_capacity(batch.records.len());
        for item in batch.records {
            let payload = match BASE64.decode(&item.payload_base64) {
                Ok(p) => p,
                Err(e) => {
                    error!(error = %e, lsn = item.lsn, "corrupt base64 payload in replication batch");
                    tracker.note_failure(
                        FollowerState::Stopped,
                        format!("corrupt payload at lsn {}", item.lsn),
                    );
                    break 'replication;
                }
            };

            let record = match Record::decode(item.kind, &payload, item.lsn) {
                Ok(Some(r)) => r,
                Ok(None) => {
                    error!(
                        lsn = item.lsn,
                        kind = item.kind,
                        "unknown record kind in replication batch"
                    );
                    tracker.note_failure(
                        FollowerState::Stopped,
                        format!("unknown record kind {} at lsn {}", item.kind, item.lsn),
                    );
                    break 'replication;
                }
                Err(e) => {
                    error!(error = %e, lsn = item.lsn, "failed to decode replicated record");
                    tracker.note_failure(
                        FollowerState::Stopped,
                        format!("undecodable record at lsn {}: {e}", item.lsn),
                    );
                    break 'replication;
                }
            };
            decoded.push((item.lsn, record));
        }

        if decoded.first().map(|(lsn, _)| *lsn) != Some(local_lsn)
            || decoded.windows(2).any(|pair| pair[1].0 != pair[0].0 + 1)
            || batch.first_lsn != Some(local_lsn)
            || batch.ending_lsn != decoded.last().map(|(lsn, _)| *lsn)
            || batch.continuation_lsn != decoded.last().map_or(local_lsn, |(lsn, _)| lsn + 1)
        {
            error!(local_lsn, "replication batch is not contiguous");
            tracker.note_failure(
                FollowerState::Stopped,
                "replication batch is not contiguous",
            );
            break 'replication;
        }

        for (lsn, record) in decoded {
            // 2. If object commit references chunked blobs, pull any missing chunks first (Data Before Metadata)
            if let Record::ObjectCommit(commit) = &record {
                if let Body::Chunked(chunks) = &commit.body {
                    for chunk_ref in chunks {
                        let hash = chunk_ref.hash;
                        let Some(verified) =
                            with_engine(&state, move |guard| guard.verify_blob(&hash)).await
                        else {
                            tracker.note_failure(FollowerState::Stopped, "engine task panicked");
                            break 'replication;
                        };

                        let needs_pull = match verified {
                            Ok(true) => false,
                            Ok(false)
                            | Err(lg_core::Error::BlobMissing { .. })
                            | Err(lg_core::Error::BlobCorrupt { .. }) => true,
                            Err(e) => {
                                error!(hash = %hash.to_hex(), error = %e, "cannot verify local replicated chunk");
                                tracker.note_failure(
                                    FollowerState::Stopped,
                                    format!("cannot verify local chunk {}: {e}", hash.to_hex()),
                                );
                                break 'replication;
                            }
                        };

                        if needs_pull {
                            // Download chunk from primary: GET /v1/blobs/{hash}
                            let blob_url = format!("{primary_base}/v1/blobs/{}", hash.to_hex());
                            let mut blob_req = client.get(&blob_url);
                            if let Some(token) = &cfg.token {
                                blob_req =
                                    blob_req.header("Authorization", format!("Bearer {token}"));
                            }

                            let blob_resp = match blob_req.send().await {
                                Ok(r) if r.status().is_success() => r,
                                Ok(r) => {
                                    warn!(hash = %hash.to_hex(), status = %r.status(), retry_in = ?retry_delay, "failed to pull missing chunk from primary; retrying");
                                    tracker.note_failure(
                                        FollowerState::Retrying,
                                        format!(
                                            "chunk {} pull answered HTTP {}",
                                            hash.to_hex(),
                                            r.status()
                                        ),
                                    );
                                    if !pause(&mut shutdown, &mut retry_delay).await {
                                        break 'replication;
                                    }
                                    continue 'replication;
                                }
                                Err(e) => {
                                    warn!(hash = %hash.to_hex(), error = %e, retry_in = ?retry_delay, "network error while pulling chunk from primary; retrying");
                                    tracker.note_failure(
                                        FollowerState::Retrying,
                                        format!("chunk {} pull failed: {e}", hash.to_hex()),
                                    );
                                    if !pause(&mut shutdown, &mut retry_delay).await {
                                        break 'replication;
                                    }
                                    continue 'replication;
                                }
                            };

                            let bytes = match blob_resp.bytes().await {
                                Ok(b) => b,
                                Err(e) => {
                                    warn!(hash = %hash.to_hex(), error = %e, retry_in = ?retry_delay, "incomplete chunk read from primary; retrying");
                                    tracker.note_failure(
                                        FollowerState::Retrying,
                                        format!("chunk {} read incomplete: {e}", hash.to_hex()),
                                    );
                                    if !pause(&mut shutdown, &mut retry_delay).await {
                                        break 'replication;
                                    }
                                    continue 'replication;
                                }
                            };

                            // Verify and store chunk locally. repair_blob
                            // checks the bytes against their address first.
                            let Some(stored) = with_engine(&state, move |guard| {
                                guard
                                    .repair_blob(&hash, &bytes)
                                    .and_then(|()| guard.verify_blob(&hash))
                            })
                            .await
                            else {
                                tracker
                                    .note_failure(FollowerState::Stopped, "engine task panicked");
                                break 'replication;
                            };
                            match stored {
                                Ok(true) => {}
                                Ok(false) => {
                                    warn!(hash = %hash.to_hex(), retry_in = ?retry_delay, "pulled chunk failed local verification; retrying");
                                    tracker.note_failure(
                                        FollowerState::Retrying,
                                        format!(
                                            "pulled chunk {} failed verification",
                                            hash.to_hex()
                                        ),
                                    );
                                    if !pause(&mut shutdown, &mut retry_delay).await {
                                        break 'replication;
                                    }
                                    continue 'replication;
                                }
                                Err(e) => {
                                    warn!(hash = %hash.to_hex(), error = %e, retry_in = ?retry_delay, "failed to store pulled chunk; retrying");
                                    tracker.note_failure(
                                        FollowerState::Retrying,
                                        format!("cannot store chunk {}: {e}", hash.to_hex()),
                                    );
                                    if !pause(&mut shutdown, &mut retry_delay).await {
                                        break 'replication;
                                    }
                                    continue 'replication;
                                }
                            }
                        }
                    }
                }
            }

            // 3. Atomically apply replicated record to local journal and
            // index.db. Authorization follows the replicated history in apply
            // order; a revocation must not wait for a restart. A promotion
            // that won the engine first ends replication here.
            let tokens = state.tokens().clone();
            let promoted = tracker.clone();
            let Some(applied) = with_engine(&state, move |guard| {
                if promoted.is_promoted() {
                    return Ok(false);
                }
                guard.apply_replicated_record(lsn, &record)?;
                crate::auth::refresh_after_replicated(&tokens, &record, guard)?;
                Ok::<bool, lg_core::Error>(true)
            })
            .await
            else {
                tracker.note_failure(FollowerState::Stopped, "engine task panicked");
                break 'replication;
            };
            match applied {
                Ok(true) => {}
                Ok(false) => {
                    info!(lsn, "node was promoted; follower replication stopped");
                    break 'replication;
                }
                Err(e) => {
                    error!(lsn, error = %e, "failed to apply replicated record to follower");
                    tracker.note_failure(
                        FollowerState::Stopped,
                        format!("cannot apply lsn {lsn}: {e}"),
                    );
                    break 'replication;
                }
            }

            tracker.update_follower(|status| status.applied_next_lsn = Some(lsn + 1));
            state.metrics().requests.fetch_add(1, Relaxed);
            retry_delay = MIN_RETRY_DELAY;
        }
    }

    tracker.update_follower(|status| {
        if matches!(
            status.state,
            FollowerState::Starting | FollowerState::Streaming | FollowerState::Retrying
        ) {
            status.state = FollowerState::Stopped;
        }
    });
}

const MIN_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Wait out one backoff step, doubling the next one. Returns `false` if the
/// node is shutting down instead.
async fn pause(shutdown: &mut broadcast::Receiver<()>, delay: &mut Duration) -> bool {
    let wait = *delay;
    *delay = (*delay * 2).min(MAX_RETRY_DELAY);
    tokio::select! {
        _ = shutdown.recv() => false,
        _ = tokio::time::sleep(wait) => true,
    }
}
