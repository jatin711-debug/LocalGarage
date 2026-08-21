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

    // Select first reachable endpoint
    let mut working_endpoint: Option<String> = None;
    let mut client: Option<HttpClient> = None;

    for ep in &ticket.endpoints {
        if !ep.starts_with("https://") {
            continue;
        }
        let Some(fingerprint) = &ticket.tls_fingerprint else {
            continue;
        };
        let follow_cfg = FollowConfig {
            primary_url: ep.clone(),
            token: ticket.token.clone(),
            insecure: false,
            ca_cert: None,
        };

        let c = match crate::replication::create_pinned_replication_client(&follow_cfg, fingerprint)
        {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!(endpoint = %ep, error = %e, "P2P pinned client construction failed");
                continue;
            }
        };
        {
            let health_url = format!("{}/v1/health", ep.trim_end_matches('/'));
            match c
                .get(&health_url)
                .timeout(Duration::from_secs(3))
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    working_endpoint = Some(ep.clone());
                    client = Some(c);
                    break;
                }
                Ok(resp) => {
                    tracing::debug!(endpoint = %ep, status = %resp.status(), "P2P peer health returned an error");
                }
                Err(e) => {
                    tracing::debug!(endpoint = %ep, error = %e, "P2P peer health failed");
                }
            }
        }
    }

    let (endpoint, client) = match (working_endpoint, client) {
        (Some(ep), Some(c)) => (ep, c),
        _ => {
            return Err("could not establish connection to any peer endpoint in ticket".into());
        }
    };

    tracing::info!(endpoint = %endpoint, node = %ticket.node_id, "Connected to P2P peer");

    // Replicate journal records starting from local next_lsn
    loop {
        let next_lsn = engine.next_lsn();
        let records_url = format!(
            "{}/v1/replication/records?from_lsn={}&limit=100",
            endpoint.trim_end_matches('/'),
            next_lsn
        );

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
        for (index, record_dto) in rep_resp.records.iter().enumerate() {
            if record_dto.lsn != next_lsn + index as u64 {
                return Err("peer returned a replication LSN gap".into());
            }
            let payload = BASE64.decode(&record_dto.payload_base64)?;
            let record =
                lg_core::journal::Record::decode(record_dto.kind, &payload, record_dto.lsn)?
                    .ok_or_else(|| format!("unknown record kind {}", record_dto.kind))?;

            // Pull any missing blobs before applying the record
            if let lg_core::journal::Record::ObjectCommit(commit) = &record {
                if let lg_core::journal::Body::Chunked(chunks) = &commit.body {
                    for chunk in chunks {
                        if !engine.verify_blob(&chunk.hash)? {
                            // Missing blob: pull from peer
                            let blob_url = format!(
                                "{}/v1/blobs/{}",
                                endpoint.trim_end_matches('/'),
                                chunk.hash.to_hex()
                            );
                            let mut b_req = client.get(&blob_url);
                            if let Some(tok) = &ticket.token {
                                b_req = b_req.header("Authorization", format!("Bearer {tok}"));
                            }
                            let b_resp = b_req.send().await?;
                            if !b_resp.status().is_success() {
                                return Err(format!(
                                    "peer rejected blob pull: {}",
                                    b_resp.status()
                                )
                                .into());
                            }
                            let blob_bytes = b_resp.bytes().await?;
                            engine.repair_blob(&chunk.hash, &blob_bytes)?;
                            if !engine.verify_blob(&chunk.hash)? {
                                return Err("repaired peer blob failed verification".into());
                            }
                            stats.blobs_repaired += 1;
                            stats.bytes_replicated += blob_bytes.len() as u64;
                        }
                    }
                }
            }

            engine.apply_replicated_record(record_dto.lsn, &record)?;
            stats.records_applied += 1;
        }

        if !rep_resp.has_more {
            break;
        }
    }

    Ok(stats)
}
