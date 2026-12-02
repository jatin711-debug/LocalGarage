//! Primary -> Follower Journal Replication & Chunk Pulling Worker.
//!
//! Follower connects to the primary endpoint, streams records starting from the local
//! next LSN, pulls missing chunk payloads directly by BLAKE3 hash into the local blob store,
//! and applies records in deterministic lockstep to its local journal and index.db.

use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::Duration;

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

pub async fn run_replication_loop(
    state: AppState,
    cfg: FollowConfig,
    mut shutdown: broadcast::Receiver<()>,
) {
    let client = match create_replication_client(&cfg) {
        Ok(c) => c,
        Err(e) => {
            error!(error = %e, "failed to build replication HTTP client; replication aborted");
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

        let engine = state.engine();
        let local_lsn = {
            let guard = engine.lock();
            guard.next_lsn()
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
                break 'replication;
            }
            warn!(status = %status, body = %body, "primary refused replication request; retrying in 2s");
            tokio::select! {
                _ = shutdown.recv() => break,
                _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
            }
        }

        let batch: ReplicationResponse = match resp.json().await {
            Ok(b) => b,
            Err(e) => {
                error!(error = %e, "failed to decode replication response from primary");
                continue;
            }
        };

        if batch.resync_required {
            error!(
                requested = local_lsn,
                floor = batch.history_floor_lsn,
                "replication history is below the retained floor"
            );
            break 'replication;
        }
        if batch.requested_lsn != local_lsn {
            error!(
                requested = local_lsn,
                returned_for = batch.requested_lsn,
                "replication response does not match request"
            );
            break 'replication;
        }

        if batch.records.is_empty() {
            if batch.continuation_lsn != local_lsn || batch.ending_lsn.is_some() || batch.has_more {
                error!(
                    local_lsn,
                    continuation = batch.continuation_lsn,
                    "empty replication response hides a journal gap"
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
                    break 'replication;
                }
                Err(e) => {
                    error!(error = %e, lsn = item.lsn, "failed to decode replicated record");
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
            break 'replication;
        }

        for (lsn, record) in decoded {
            // 2. If object commit references chunked blobs, pull any missing chunks first (Data Before Metadata)
            if let Record::ObjectCommit(commit) = &record {
                if let Body::Chunked(chunks) = &commit.body {
                    for chunk_ref in chunks {
                        let hash = chunk_ref.hash;
                        let verified = {
                            let guard = engine.lock();
                            guard.verify_blob(&hash)
                        };

                        let needs_pull = match verified {
                            Ok(true) => false,
                            Ok(false)
                            | Err(lg_core::Error::BlobMissing { .. })
                            | Err(lg_core::Error::BlobCorrupt { .. }) => true,
                            Err(e) => {
                                error!(hash = %hash.to_hex(), error = %e, "cannot verify local replicated chunk");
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
                                    if !pause(&mut shutdown, &mut retry_delay).await {
                                        break 'replication;
                                    }
                                    continue 'replication;
                                }
                                Err(e) => {
                                    warn!(hash = %hash.to_hex(), error = %e, retry_in = ?retry_delay, "network error while pulling chunk from primary; retrying");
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
                                    if !pause(&mut shutdown, &mut retry_delay).await {
                                        break 'replication;
                                    }
                                    continue 'replication;
                                }
                            };

                            // Verify and store chunk locally. repair_blob
                            // checks the bytes against their address first.
                            let stored = {
                                let mut guard = engine.lock();
                                guard
                                    .repair_blob(&hash, &bytes)
                                    .and_then(|()| guard.verify_blob(&hash))
                            };
                            match stored {
                                Ok(true) => {}
                                Ok(false) => {
                                    warn!(hash = %hash.to_hex(), retry_in = ?retry_delay, "pulled chunk failed local verification; retrying");
                                    if !pause(&mut shutdown, &mut retry_delay).await {
                                        break 'replication;
                                    }
                                    continue 'replication;
                                }
                                Err(e) => {
                                    warn!(hash = %hash.to_hex(), error = %e, retry_in = ?retry_delay, "failed to store pulled chunk; retrying");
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

            // 3. Atomically apply replicated record to local journal and index.db
            {
                let mut guard = engine.lock();
                if let Err(e) = guard.apply_replicated_record(lsn, &record) {
                    error!(lsn, error = %e, "failed to apply replicated record to follower");
                    break 'replication;
                }
                // Authorization follows the replicated history in apply
                // order; a revocation must not wait for a restart.
                if let Err(e) =
                    crate::auth::refresh_after_replicated(state.tokens(), &record, &guard)
                {
                    error!(lsn, error = %e, "failed to refresh authorization after replication");
                    break 'replication;
                }
            }

            state.metrics().requests.fetch_add(1, Relaxed);
            retry_delay = MIN_RETRY_DELAY;
        }
    }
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
