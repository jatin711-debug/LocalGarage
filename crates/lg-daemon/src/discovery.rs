//! Local Area Network (LAN) Peer Auto-Discovery.
//!
//! Storage nodes announce themselves on the LAN and listen for peer discovery queries.
//! Clients and administrators can run `lg discover` to find all LocalGarage instances
//! without knowing their IP addresses in advance.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::sync::broadcast;
use tracing::{debug, warn};

pub const DISCOVERY_PORT: u16 = 7701;
pub const DISCOVERY_MAGIC: &[u8] = b"LG_DISCOVER_V1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveredNode {
    pub node_id: String,
    pub endpoint: String,
    pub role: String,
    pub tls: bool,
}

/// Run the background UDP discovery responder on a LocalGarage node.
pub async fn run_discovery_responder(
    node_info: DiscoveredNode,
    mut shutdown: broadcast::Receiver<()>,
) {
    let bind_addr: SocketAddr = ([0, 0, 0, 0], DISCOVERY_PORT).into();
    let socket = match UdpSocket::bind(bind_addr).await {
        Ok(s) => {
            let _ = s.set_broadcast(true);
            Arc::new(s)
        }
        Err(e) => {
            debug!(error = %e, "could not bind discovery port {DISCOVERY_PORT}; LAN discovery disabled");
            return;
        }
    };

    let response_bytes = match serde_json::to_vec(&node_info) {
        Ok(b) => b,
        Err(_) => return,
    };

    let mut buf = [0u8; 512];
    loop {
        tokio::select! {
            _ = shutdown.recv() => break,
            res = socket.recv_from(&mut buf) => {
                match res {
                    Ok((len, peer_addr)) => {
                        if &buf[..len] == DISCOVERY_MAGIC {
                            let _ = socket.send_to(&response_bytes, peer_addr).await;
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, "discovery socket recv error");
                    }
                }
            }
        }
    }
}

/// Discover all LocalGarage nodes on the local area network.
pub async fn discover_lan_nodes(
    timeout_duration: Duration,
) -> std::io::Result<Vec<DiscoveredNode>> {
    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    socket.set_broadcast(true)?;

    let broadcast_target: SocketAddr = ([255, 255, 255, 255], DISCOVERY_PORT).into();
    socket.send_to(DISCOVERY_MAGIC, broadcast_target).await?;

    let mut nodes = Vec::new();
    let mut seen_node_ids = HashSet::new();
    let mut buf = [0u8; 1024];

    let start = tokio::time::Instant::now();
    while start.elapsed() < timeout_duration {
        let remaining = timeout_duration.saturating_sub(start.elapsed());
        let res = tokio::time::timeout(remaining, socket.recv_from(&mut buf)).await;

        match res {
            Ok(Ok((len, _peer))) => {
                if let Ok(node) = serde_json::from_slice::<DiscoveredNode>(&buf[..len]) {
                    if seen_node_ids.insert(node.node_id.clone()) {
                        nodes.push(node);
                    }
                }
            }
            Ok(Err(_)) => break,
            Err(_) => break, // Timeout expired
        }
    }

    Ok(nodes)
}
