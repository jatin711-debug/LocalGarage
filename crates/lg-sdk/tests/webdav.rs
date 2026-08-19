use axum::http::StatusCode;
use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{mint, TokenStore};
use lg_daemon::{router, AppState, DaemonConfig};
use lg_sdk::webdav::serve_webdav;
use lg_sdk::{Client, VirtualFileSystem};
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;

#[tokio::test]
async fn test_webdav_loopback_bridge_operations() {
    let dir = tempdir().unwrap();
    init(dir.path()).unwrap();

    let (mut engine, _) =
        Engine::open(dir.path(), PlatformDurability, EngineConfig::default()).unwrap();
    let token = mint(&mut engine, "webdav-test").unwrap();
    let tokens = TokenStore::load(&engine).unwrap();

    let daemon_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let daemon_addr = daemon_listener.local_addr().unwrap();

    let daemon_config = DaemonConfig {
        bind: daemon_addr,
        scrub_interval: None,
        gc_interval: None,
        session_sweep_interval: None,
        ..DaemonConfig::default()
    };
    let state = AppState::new(engine, tokens, daemon_config);

    tokio::spawn(async move {
        let _ = axum::serve(daemon_listener, router(state)).await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    // Setup SDK Client & VFS
    let client = Client::with_token(format!("http://{daemon_addr}"), token.secret).unwrap();
    let vfs = Arc::new(VirtualFileSystem::new(client));

    // Start WebDAV Server
    let dav_addr = serve_webdav(vfs.clone(), "127.0.0.1:0".parse().unwrap(), false)
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(50)).await;

    let http_client = reqwest::Client::new();
    let dav_url = format!("http://{dav_addr}");

    // 1. Test OPTIONS
    let resp = http_client
        .request(
            reqwest::Method::from_bytes(b"OPTIONS").unwrap(),
            format!("{dav_url}/"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("DAV").unwrap(), "1, 2");

    // 2. Test PUT /docs/hello.txt
    let put_resp = http_client
        .put(format!("{dav_url}/docs/hello.txt"))
        .body("Hello from WebDAV Native Mount!")
        .send()
        .await
        .unwrap();
    assert_eq!(put_resp.status(), StatusCode::CREATED);

    // 3. Test PROPFIND /
    let propfind_resp = http_client
        .request(
            reqwest::Method::from_bytes(b"PROPFIND").unwrap(),
            format!("{dav_url}/"),
        )
        .header("Depth", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(propfind_resp.status(), StatusCode::MULTI_STATUS);
    let xml = propfind_resp.text().await.unwrap();
    assert!(xml.contains("<D:multistatus"));
    assert!(xml.contains("docs"));

    // 4. Test GET /docs/hello.txt (Full)
    let get_resp = http_client
        .get(format!("{dav_url}/docs/hello.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(get_resp.status(), StatusCode::OK);
    let body = get_resp.text().await.unwrap();
    assert_eq!(body, "Hello from WebDAV Native Mount!");

    // 5. Test GET /docs/hello.txt (Ranged HTTP 206)
    let range_resp = http_client
        .get(format!("{dav_url}/docs/hello.txt"))
        .header("Range", "bytes=0-4")
        .send()
        .await
        .unwrap();
    assert_eq!(range_resp.status(), StatusCode::PARTIAL_CONTENT);
    let range_body = range_resp.text().await.unwrap();
    assert_eq!(range_body, "Hello");

    // 6. Test DELETE /docs/hello.txt
    let del_resp = http_client
        .delete(format!("{dav_url}/docs/hello.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);

    // 7. Verify file is gone
    let check_resp = http_client
        .get(format!("{dav_url}/docs/hello.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(check_resp.status(), StatusCode::NOT_FOUND);
}
