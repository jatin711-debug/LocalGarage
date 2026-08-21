use std::net::SocketAddr;
use std::time::Duration;

use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::TokenStore;
use lg_daemon::p2p::{run_p2p_sync, P2pTicket};
use lg_daemon::tls::{cert_fingerprint, ensure_node_certificate, load_server_config};
use lg_daemon::{router, AppState, DaemonConfig};
use tempfile::TempDir;
use tokio::net::TcpListener;

async fn spawn_node(
    data_dir: &std::path::Path,
) -> (SocketAddr, tokio::sync::broadcast::Sender<()>, AppState) {
    let _ = init(data_dir);
    let (engine, _) = Engine::open(
        data_dir,
        PlatformDurability,
        EngineConfig {
            gc_grace: Duration::ZERO,
            free_bytes_floor: 0,
            free_fraction_floor: 0.0,
            ..EngineConfig::default()
        },
    )
    .unwrap();

    let cert_path = data_dir.join("tls").join("cert.pem");
    let key_path = data_dir.join("tls").join("key.pem");
    ensure_node_certificate(&engine.node_id().to_string(), &cert_path, &key_path).unwrap();
    let tls_acceptor =
        tokio_rustls::TlsAcceptor::from(load_server_config(&cert_path, &key_path).unwrap());

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::broadcast::channel::<()>(1);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let config = DaemonConfig {
        bind: addr,
        allow_anonymous: true,
        scrub_interval: None,
        gc_interval: None,
        session_sweep_interval: None,
        tls: Some(lg_daemon::tls::TlsConfig::new(&cert_path, &key_path)),
        follow: None,
        sync_follower: None,
        ..DaemonConfig::default()
    };

    let tokens = TokenStore::load(&engine).unwrap();
    let app_state = AppState::new(engine, tokens, config);
    let app = router(app_state.clone());

    tokio::spawn(async move {
        loop {
            tokio::select! {
                Ok((stream, _)) = listener.accept() => {
                    let app = app.clone();
                    let tls_acceptor = tls_acceptor.clone();
                    tokio::spawn(async move {
                        let Ok(stream) = tls_acceptor.accept(stream).await else {
                            return;
                        };
                        let io = TokioIo::new(stream);
                        let _ = Builder::new(TokioExecutor::new())
                            .serve_connection(io, hyper_util::service::TowerToHyperService::new(app))
                            .await;
                    });
                }
                _ = shutdown_rx.recv() => {
                    break;
                }
            }
        }
    });

    (addr, shutdown_tx, app_state)
}

#[tokio::test]
async fn test_p2p_ticket_serialization_round_trip() {
    let ticket = P2pTicket::new(
        "node_1234567890abcdef",
        vec![
            "http://198.51.100.42:7700".to_string(),
            "https://relay.localgarage.io:7700".to_string(),
        ],
        Some("secret-bearer-token-123".to_string()),
        Some("SHA256:abc123def456".to_string()),
    );

    let encoded = ticket.encode().unwrap();
    assert!(encoded.starts_with("lg-ticket://"));

    let decoded = P2pTicket::decode(&encoded).unwrap();
    assert_eq!(ticket, decoded);
}

#[tokio::test]
async fn test_p2p_sync_across_nodes() {
    let tmp_node1 = TempDir::new().unwrap();
    let tmp_node2 = TempDir::new().unwrap();

    // 1. Spawn Node 1 (Primary with data)
    let (addr1, _shutdown1, state1) = spawn_node(tmp_node1.path()).await;
    let url1 = format!("https://{addr1}");

    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .build()
        .unwrap();

    // Put several objects into Node 1
    client
        .put(format!("{url1}/v1/objects/doc1.txt"))
        .body("hello p2p world 1")
        .send()
        .await
        .unwrap();

    let large_data = vec![77u8; 120_000]; // 120 KB
    client
        .put(format!("{url1}/v1/objects/large.dat"))
        .body(large_data.clone())
        .send()
        .await
        .unwrap();

    // 2. Mint P2P ticket for Node 1
    let ticket = P2pTicket::new(
        state1.engine().lock().node_id().to_string(),
        vec![url1.clone()],
        None,
        Some(format!(
            "SHA256:{}",
            cert_fingerprint(&tmp_node1.path().join("tls").join("cert.pem")).unwrap()
        )),
    );
    let ticket_str = ticket.encode().unwrap();

    // 3. Open Node 2 directly and run P2P sync using the ticket
    let _ = init(tmp_node2.path());
    let (mut engine2, _) = Engine::open(
        tmp_node2.path(),
        PlatformDurability,
        EngineConfig::default(),
    )
    .unwrap();

    let decoded_ticket = P2pTicket::decode(&ticket_str).unwrap();
    let stats = run_p2p_sync(&mut engine2, &decoded_ticket).await.unwrap();

    assert_eq!(stats.records_applied, 2);
    assert_eq!(stats.blobs_repaired, 1);
    assert_eq!(stats.bytes_replicated, 120_000);

    // 4. Verify Node 2 has the identical object data
    let mut out1 = Vec::new();
    let mut out2 = Vec::new();
    engine2.get("doc1.txt", &mut out1).unwrap();
    engine2.get("large.dat", &mut out2).unwrap();

    assert_eq!(out1, b"hello p2p world 1");
    assert_eq!(out2, large_data);
}
