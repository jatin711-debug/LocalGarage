//! Primary -> Follower Journal Replication & Chunk Pulling Worker.
//!
//! Follower connects to the primary endpoint, streams records starting from the local
//! next LSN, pulls missing chunk payloads directly by BLAKE3 hash into the local blob store,
//! and applies records in deterministic lockstep to its local journal and index.db.

use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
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
    pub records: Vec<ReplicatedRecordDto>,
    pub highest_lsn: u64,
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

    loop {
        tokio::select! {
            _ = shutdown.recv() => {
                info!("replication worker shutting down");
                break;
            }
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }

        let engine = state.engine();
        let local_lsn = {
            let guard = match engine.lock() {
                Ok(g) => g,
                Err(e) => {
                    error!(error = %e, "engine mutex poisoned in replication worker");
                    break;
                }
            };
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

        if batch.records.is_empty() {
            // Up to date
            tokio::select! {
                _ = shutdown.recv() => break,
                _ = tokio::time::sleep(Duration::from_millis(250)) => continue,
            }
        }

        for item in batch.records {
            let payload = match BASE64.decode(&item.payload_base64) {
                Ok(p) => p,
                Err(e) => {
                    error!(error = %e, lsn = item.lsn, "corrupt base64 payload in replication batch");
                    break;
                }
            };

            let record = match Record::decode(item.kind, &payload, item.lsn) {
                Ok(Some(r)) => r,
                Ok(None) => {
                    // Unknown optional record kind, skip
                    continue;
                }
                Err(e) => {
                    error!(error = %e, lsn = item.lsn, "failed to decode replicated record");
                    break;
                }
            };

            // 2. If object commit references chunked blobs, pull any missing chunks first (Data Before Metadata)
            if let Record::ObjectCommit(commit) = &record {
                if let Body::Chunked(chunks) = &commit.body {
                    for chunk_ref in chunks {
                        let hash = chunk_ref.hash;
                        let missing = {
                            let guard = match engine.lock() {
                                Ok(g) => g,
                                Err(_) => break,
                            };
                            let mut buf = Vec::new();
                            guard.read_blob(&hash, &mut buf).unwrap_or(None).is_none()
                        };

                        if missing {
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
                                    error!(hash = %hash.to_hex(), status = %r.status(), "failed to pull missing chunk from primary");
                                    break;
                                }
                                Err(e) => {
                                    error!(hash = %hash.to_hex(), error = %e, "network error while pulling chunk from primary");
                                    break;
                                }
                            };

                            let bytes = match blob_resp.bytes().await {
                                Ok(b) => b,
                                Err(e) => {
                                    error!(hash = %hash.to_hex(), error = %e, "incomplete chunk read from primary");
                                    break;
                                }
                            };

                            // Verify and store chunk locally
                            let mut guard = match engine.lock() {
                                Ok(g) => g,
                                Err(_) => break,
                            };
                            if let Err(e) = guard.repair_blob(&hash, &bytes) {
                                error!(hash = %hash.to_hex(), error = %e, "failed to link pulled chunk into local blob store");
                                break;
                            }
                        }
                    }
                }
            }

            // 3. Atomically apply replicated record to local journal and index.db
            {
                let mut guard = match engine.lock() {
                    Ok(g) => g,
                    Err(_) => break,
                };
                if let Err(e) = guard.apply_replicated_record(item.lsn, &record) {
                    error!(lsn = item.lsn, error = %e, "failed to apply replicated record to follower");
                    break;
                }
            }

            state.metrics().requests.fetch_add(1, Relaxed);
        }
    }
}
