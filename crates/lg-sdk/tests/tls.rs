use std::time::Duration;

use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{mint, TokenStore};
use lg_daemon::tls::{ensure_node_certificate, TlsConfig};
use lg_daemon::{serve, AppState, DaemonConfig};
use lg_sdk::Client;

#[tokio::test]
async fn daemon_serves_https_and_sdk_connects_with_root_cert() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    init(&root).unwrap();

    let secret = {
        let (mut engine, _) =
            Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
        mint(&mut engine, "primary").unwrap().secret
    };

    let (engine, _) = Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
    let tokens = TokenStore::load(&engine).unwrap();

    let cert_path = root.join("tls").join("cert.pem");
    let key_path = root.join("tls").join("key.pem");
    let fp = ensure_node_certificate(&engine.node_id().to_string(), &cert_path, &key_path).unwrap();
    assert!(!fp.is_empty());

    let addr = {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap()
    };

    let config = DaemonConfig {
        bind: addr,
        tls: Some(TlsConfig::new(cert_path.clone(), key_path)),
        scrub_interval: None,
        gc_interval: None,
        session_sweep_interval: None,
        ..DaemonConfig::default()
    };
    let state = AppState::new(engine, tokens, config);

    tokio::spawn(async move {
        let _ = serve(state).await;
    });

    tokio::time::sleep(Duration::from_millis(150)).await;

    let endpoint = format!("https://localhost:{}", addr.port());

    // A self-signed endpoint must not be silently trusted by the normal URI
    // constructor. Only an explicit CA, exact fingerprint, or insecure opt-out
    // may establish trust.
    let default_client = Client::from_uri(&endpoint, Some(secret.clone()), false).unwrap();
    assert!(default_client.health().await.is_err());

    let pinned_uri = format!("lg://node@localhost:{}?fp={fp}", addr.port());
    let pinned_client = Client::from_uri(&pinned_uri, Some(secret.clone()), false).unwrap();
    assert_eq!(pinned_client.health().await.unwrap().status, "ok");

    let wrong_pin = "00".repeat(32);
    let wrong_uri = format!("lg://node@localhost:{}?fp={wrong_pin}", addr.port());
    let wrong_client = Client::from_uri(&wrong_uri, Some(secret.clone()), false).unwrap();
    assert!(wrong_client.health().await.is_err());

    // Connect with SDK using root cert PEM.
    let cert_pem = std::fs::read(&cert_path).unwrap();
    let client = Client::with_root_certificate(&endpoint, Some(secret.clone()), &cert_pem).unwrap();

    // 1. Health check over HTTPS
    let health = client.health().await.unwrap();
    assert_eq!(health.status, "ok");

    // 2. Put & Get over HTTPS
    let meta = client
        .put("tls_test.txt", &b"secure payload over TLS"[..])
        .await
        .unwrap();
    assert_eq!(meta.name, "tls_test.txt");

    let downloaded = client.get("tls_test.txt").await.unwrap();
    assert_eq!(downloaded, b"secure payload over TLS");

    // 3. Connect with danger_insecure_tls
    let insecure_client = Client::danger_insecure_tls(&endpoint, Some(secret)).unwrap();
    let downloaded2 = insecure_client.get("tls_test.txt").await.unwrap();
    assert_eq!(downloaded2, b"secure payload over TLS");
}
