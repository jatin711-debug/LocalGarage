//! NAT diagnostics, UPnP gateway discovery, and STUN public IP discovery.
//!
//! Gateway discovery must not be confused with a successful TCP port mapping.
//! Until the daemon completes and verifies an IGD `AddPortMapping` request, it
//! advertises only its reachable LAN endpoint and reports `upnp_mapped=false`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tracing::debug;

/// Public STUN servers used to resolve the node's external WAN IP.
pub const DEFAULT_STUN_SERVERS: &[&str] = &[
    "stun.l.google.com:19302",
    "stun1.l.google.com:19302",
    "stun2.l.google.com:19302",
];

const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_MAGIC_COOKIE: u32 = 0x2112A442;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteAccessInfo {
    pub local_ip: IpAddr,
    pub local_port: u16,
    pub public_ip: Option<IpAddr>,
    pub public_port: u16,
    pub upnp_mapped: bool,
    pub magic_uri: String,
    pub public_url: Option<String>,
}

/// Resolve the public WAN IP and external port using STUN (RFC 5389).
/// Races all configured STUN servers concurrently and returns the first valid answer.
pub async fn resolve_public_ip(stun_servers: &[&str]) -> Option<(IpAddr, u16)> {
    let mut set = tokio::task::JoinSet::new();
    for &server in stun_servers {
        let server = server.to_string();
        set.spawn(async move { query_stun(&server).await });
    }
    while let Some(res) = set.join_next().await {
        if let Ok(Ok(addr)) = res {
            set.abort_all();
            return Some(addr);
        }
    }
    None
}

async fn query_stun(server_addr: &str) -> std::io::Result<(IpAddr, u16)> {
    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    socket.connect(server_addr).await?;

    // Build STUN Binding Request header (20 bytes)
    // 0..2: Message Type (0x0001)
    // 2..4: Message Length (0x0000)
    // 4..8: Magic Cookie (0x2112A442)
    // 8..20: Transaction ID (12 bytes)
    let mut request = [0u8; 20];
    request[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    request[2..4].copy_from_slice(&0u16.to_be_bytes());
    request[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    for (i, byte) in request.iter_mut().enumerate().skip(8) {
        *byte = (i * 17) as u8;
    }

    socket.send(&request).await?;

    let mut buf = [0u8; 512];
    let len = tokio::time::timeout(Duration::from_secs(2), socket.recv(&mut buf))
        .await
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "STUN request timed out")
        })??;

    if len < 20 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "short STUN response",
        ));
    }

    let cookie = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if cookie != STUN_MAGIC_COOKIE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid STUN cookie",
        ));
    }

    // Parse STUN attributes
    let mut offset = 20;
    while offset + 4 <= len {
        let attr_type = u16::from_be_bytes([buf[offset], buf[offset + 1]]);
        let attr_len = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]) as usize;
        offset += 4;

        if offset + attr_len > len {
            break;
        }

        if attr_type == ATTR_XOR_MAPPED_ADDRESS && attr_len >= 8 {
            let family = buf[offset + 1];
            let xor_port = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]);
            let port = xor_port ^ (STUN_MAGIC_COOKIE >> 16) as u16;

            if family == 0x01 && attr_len >= 8 {
                // IPv4
                let xor_ip = u32::from_be_bytes([
                    buf[offset + 4],
                    buf[offset + 5],
                    buf[offset + 6],
                    buf[offset + 7],
                ]);
                let ip_u32 = xor_ip ^ STUN_MAGIC_COOKIE;
                return Ok((IpAddr::V4(Ipv4Addr::from(ip_u32)), port));
            }
        } else if attr_type == ATTR_MAPPED_ADDRESS && attr_len >= 8 {
            let family = buf[offset + 1];
            let port = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]);
            if family == 0x01 && attr_len >= 8 {
                let ip = Ipv4Addr::new(
                    buf[offset + 4],
                    buf[offset + 5],
                    buf[offset + 6],
                    buf[offset + 7],
                );
                return Ok((IpAddr::V4(ip), port));
            }
        }

        offset += (attr_len + 3) & !3; // 4-byte aligned
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "no mapped address found in STUN response",
    ))
}

/// Attempt to discover local private IP address.
pub fn get_local_ip() -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    // Connecting to a public IP without sending packets reveals the default outbound interface IP
    socket.connect("8.8.8.8:80").ok()?;
    socket.local_addr().ok().map(|addr| addr.ip())
}

/// Discover an UPnP gateway.
///
/// This intentionally returns `false` after discovery because SSDP alone does
/// not create a mapping. A future implementation may return `true` only after
/// an IGD `AddPortMapping` request and verification succeed.
pub async fn try_upnp_port_forward(local_ip: IpAddr, local_port: u16, external_port: u16) -> bool {
    let ssdp_msg = concat!(
        "M-SEARCH * HTTP/1.1\r\n",
        "HOST: 239.255.255.250:1900\r\n",
        "ST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n",
        "MAN: \"ssdp:discover\"\r\n",
        "MX: 2\r\n\r\n"
    );

    let socket = match UdpSocket::bind("0.0.0.0:0").await {
        Ok(s) => s,
        Err(_) => return false,
    };
    let _ = socket.set_broadcast(true);

    let multicast_addr: SocketAddr = match "239.255.255.250:1900".parse() {
        Ok(addr) => addr,
        Err(_) => return false,
    };
    if socket
        .send_to(ssdp_msg.as_bytes(), multicast_addr)
        .await
        .is_err()
    {
        return false;
    }

    let mut buf = [0u8; 1024];
    let res = tokio::time::timeout(Duration::from_secs(2), socket.recv_from(&mut buf)).await;
    if let Ok(Ok((len, _peer))) = res {
        let response_str = String::from_utf8_lossy(&buf[..len]);
        if response_str.contains("LOCATION:") || response_str.contains("location:") {
            debug!(
                local = %local_ip,
                port = local_port,
                ext_port = external_port,
                "UPnP gateway detected, but no AddPortMapping request was made"
            );
            return false;
        }
    }

    false
}

/// Configure and compute remote access URLs, UPnP, and STUN resolution.
pub async fn setup_auto_remote(
    local_port: u16,
    node_id: &str,
    tls_fingerprint: Option<String>,
) -> RemoteAccessInfo {
    let local_ip = get_local_ip().unwrap_or(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)));

    // 1. Attempt UPnP port forward on home router
    let upnp_mapped = try_upnp_port_forward(local_ip, local_port, local_port).await;

    // 2. Resolve the public WAN IP for diagnostics. A STUN UDP mapping does
    // not prove that the daemon's TCP listener is reachable on the same port.
    let public_ip = resolve_public_ip(DEFAULT_STUN_SERVERS)
        .await
        .map(|(ip, _port)| ip);

    // 3. Advertise a public endpoint only after a real TCP mapping succeeds.
    // Until then the Magic URI remains a usable LAN connection rather than an
    // attractive but unreachable WAN address.
    let host = if upnp_mapped {
        public_ip.unwrap_or(local_ip).to_string()
    } else {
        local_ip.to_string()
    };
    let port = local_port;

    let proto = if tls_fingerprint.is_some() {
        "https"
    } else {
        "http"
    };
    let public_url = if upnp_mapped {
        public_ip.map(|ip| format!("{proto}://{ip}:{port}"))
    } else {
        None
    };

    let mut magic_uri = format!("lg://{node_id}@{host}:{port}");
    let mut params = Vec::new();
    if let Some(fp) = &tls_fingerprint {
        params.push(format!("fp={fp}"));
    }
    if !params.is_empty() {
        magic_uri.push('?');
        magic_uri.push_str(&params.join("&"));
    }

    RemoteAccessInfo {
        local_ip,
        local_port,
        public_ip,
        public_port: port,
        upnp_mapped,
        magic_uri,
        public_url,
    }
}
