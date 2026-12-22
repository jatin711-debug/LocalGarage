//! WAN Peer-to-Peer (P2P) Replication & Direct Punching.
//!
//! Provides ticket-based P2P connection exchange, NAT traversal, and secure
//! direct-streaming journal replication over WAN / internet.

use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64URL;
use base64::Engine as _;
use lg_core::chunk::Chunker;
use lg_core::durability::Durability;
use lg_core::engine::Engine;
use reqwest::Client as HttpClient;
use serde::{Deserialize, Serialize};

use crate::replication::FollowConfig;

/// A self-contained ticket allowing another node anywhere on the internet
/// to replicate directly from this node.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct P2pTicket {
    pub node_id: String,
    pub endpoints: Vec<String>,
    pub token: Option<String>,
    pub tls_fingerprint: Option<String>,
}

impl P2pTicket {
    pub fn new(
        node_id: impl Into<String>,
        endpoints: Vec<String>,
        token: Option<String>,
        tls_fingerprint: Option<String>,
    ) -> Self {
        P2pTicket {
            node_id: node_id.into(),
            endpoints,
            token,
            tls_fingerprint,
        }
    }

    /// Encode ticket into a portable `lg-ticket://<base64>` string.
    pub fn encode(&self) -> Result<String, serde_json::Error> {
        let json = serde_json::to_vec(self)?;
        Ok(format!("lg-ticket://{}", BASE64URL.encode(&json)))
    }

    /// Decode a ticket from an `lg-ticket://...` string or raw base64.
    pub fn decode(ticket_str: &str) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let raw = ticket_str.trim();
        let payload_b64 = if let Some(stripped) = raw.strip_prefix("lg-ticket://") {
            stripped
        } else {
            raw
        };

        let decoded_bytes = BASE64URL.decode(payload_b64.as_bytes())?;
        let ticket: P2pTicket = serde_json::from_slice(&decoded_bytes)?;
        Ok(ticket)
    }
}

/// Statistics from a P2P synchronization pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct P2pSyncStats {
    pub records_applied: u64,
    pub blobs_repaired: u64,
    pub bytes_replicated: u64,
}

/// Run an active P2P replication sync pass against a remote peer ticket.
pub async fn run_p2p_sync<D: Durability + Clone, C: Chunker>(
    engine: &mut Engine<D, C>,
    ticket: &P2pTicket,
) -> Result<P2pSyncStats, Box<dyn std::error::Error + Send + Sync>> {
    let mut stats = P2pSyncStats::default();

    // Race all pinned HTTPS endpoints concurrently so unreachable LAN/WAN
    // candidates do not burn serial 3s timeouts before trying the next one.
    let mut probes = tokio::task::JoinSet::new();
    if let Some(fingerprint) = &ticket.tls_fingerprint {
        for ep in &ticket.endpoints {
            if !ep.starts_with("https://") {
                continue;
            }
            let follow_cfg = FollowConfig {
                primary_url: ep.clone(),
                token: ticket.token.clone(),
                insecure: false,
                ca_cert: None,
            };
            let c = match crate::replication::create_pinned_replication_client(
                &follow_cfg,
                fingerprint,
            ) {
                Ok(c) => c,
                Err(e) => {
                    tracing::debug!(endpoint = %ep, error = %e, "P2P pinned client construction failed");
                    continue;
                }
            };
            let ep = ep.clone();
            probes.spawn(async move {
                let health_url = format!("{}/v1/health", ep.trim_end_matches('/'));
                match c
                    .get(&health_url)
                    .timeout(Duration::from_secs(3))
                    .send()
                    .await
                {
                    Ok(resp) if resp.status().is_success() => Some((ep, c)),
                    Ok(resp) => {
                        tracing::debug!(endpoint = %ep, status = %resp.status(), "P2P peer health returned an error");
                        None
                    }
                    Err(e) => {
                        tracing::debug!(endpoint = %ep, error = %e, "P2P peer health failed");
                        None
                    }
                }
            });
        }
    }

    let mut chosen: Option<(String, HttpClient)> = None;
    while let Some(res) = probes.join_next().await {
        if let Ok(Some(pair)) = res {
            probes.abort_all();
            chosen = Some(pair);
            break;
        }
    }

    let (endpoint, client) =
        chosen.ok_or("could not establish connection to any peer endpoint in ticket")?;

    let base = endpoint.trim_end_matches('/').to_string();
    tracing::info!(endpoint = %endpoint, node = %ticket.node_id, "Connected to P2P peer");

    const P2P_CHUNK_CONCURRENCY: usize = 4;

    // Replicate journal records starting from local next_lsn
    loop {
        let next_lsn = engine.next_lsn();
        let records_url = format!("{base}/v1/replication/records?from_lsn={next_lsn}&limit=100");

        let mut req = client.get(&records_url);
        if let Some(tok) = &ticket.token {
            req = req.header("Authorization", format!("Bearer {tok}"));
        }

        let resp = req.send().await?;
        if !resp.status().is_success() {
            break;
        }

        let rep_resp: crate::replication::ReplicationResponse = resp.json().await?;
        if rep_resp.resync_required || rep_resp.requested_lsn != next_lsn {
            return Err("peer requires a full resync or returned a mismatched batch".into());
        }
        if rep_resp.records.is_empty() {
            if rep_resp.continuation_lsn != next_lsn || rep_resp.has_more {
                return Err("peer returned an empty non-contiguous replication batch".into());
            }
            break;
        }

        use base64::engine::general_purpose::STANDARD as BASE64;
        let mut decoded = Vec::with_capacity(rep_resp.records.len());
        let mut missing_chunks = Vec::new();
        let mut seen_chunks = std::collections::HashSet::new();

        for (index, record_dto) in rep_resp.records.iter().enumerate() {
            if record_dto.lsn != next_lsn + index as u64 {
                return Err("peer returned a replication LSN gap".into());
            }
            let payload = BASE64.decode(&record_dto.payload_base64)?;
            let record =
                lg_core::journal::Record::decode(record_dto.kind, &payload, record_dto.lsn)?
                    .ok_or_else(|| format!("unknown record kind {}", record_dto.kind))?;

            if let lg_core::journal::Record::ObjectCommit(commit) = &record {
                if let lg_core::journal::Body::Chunked(chunks) = &commit.body {
                    for chunk in chunks {
                        if seen_chunks.insert(chunk.hash) && !engine.verify_blob(&chunk.hash)? {
                            missing_chunks.push(chunk.hash);
                        }
                    }
                }
            }
            decoded.push((record_dto.lsn, record));
        }

        // Pull missing chunks concurrently (bounded) before committing metadata.
        let mut iter = missing_chunks.into_iter();
        let mut in_flight = tokio::task::JoinSet::new();
        loop {
            while in_flight.len() < P2P_CHUNK_CONCURRENCY {
                let Some(hash) = iter.next() else { break };
                let client = client.clone();
                let base = base.clone();
                let token = ticket.token.clone();
                in_flight.spawn(async move {
                    let blob_url = format!("{base}/v1/blobs/{}", hash.to_hex());
                    let mut b_req = client.get(&blob_url);
                    if let Some(tok) = &token {
                        b_req = b_req.header("Authorization", format!("Bearer {tok}"));
                    }
                    let b_resp = b_req.send().await.map_err(|e| e.to_string())?;
                    if !b_resp.status().is_success() {
                        return Err(format!("peer rejected blob pull: {}", b_resp.status()));
                    }
                    let blob_bytes = b_resp.bytes().await.map_err(|e| e.to_string())?;
                    Ok::<_, String>((hash, blob_bytes))
                });
            }
            let Some(res) = in_flight.join_next().await else {
                break;
            };
            let (hash, blob_bytes) = res.map_err(|e| format!("chunk pull task failed: {e}"))??;
            // repair_blob cryptographically verifies bytes against hash before storing.
            engine.repair_blob(&hash, &blob_bytes)?;
            stats.blobs_repaired += 1;
            stats.bytes_replicated += blob_bytes.len() as u64;
        }

        let applied = engine.apply_replicated_batch(&decoded)?;
        stats.records_applied += applied as u64;

        if !rep_resp.has_more {
            break;
        }
    }

    Ok(stats)
}
