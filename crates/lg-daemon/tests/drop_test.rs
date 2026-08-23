use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{create_account, mint_user_token, TokenStore};
use lg_daemon::{router, AppState, DaemonConfig};
use std::net::SocketAddr;
use tempfile::tempdir;
use tokio::net::TcpListener;

async fn spawn_test_server(allow_anonymous: bool) -> (String, AppState, tempfile::TempDir) {
    let dir = tempdir().unwrap();
    init(dir.path()).unwrap();
    let (engine, _) =
        Engine::open(dir.path(), PlatformDurability, EngineConfig::default()).unwrap();
    let tokens = TokenStore::load(&engine).unwrap();
    let config = DaemonConfig {
        allow_anonymous,
        ..DaemonConfig::default()
    };
    let state = AppState::new(engine, tokens, config);
    let app = router(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    (format!("http://{addr}"), state, dir)
}

async fn spawn_scoped_server() -> (String, tempfile::TempDir, String, String, String) {
    let dir = tempdir().unwrap();
    init(dir.path()).unwrap();
    let (mut engine, _) =
        Engine::open(dir.path(), PlatformDurability, EngineConfig::default()).unwrap();
    let admin = create_account(&mut engine, "admin", "admin-password-123", "admin", None).unwrap();
    let member =
        create_account(&mut engine, "member", "member-password-123", "member", None).unwrap();
    let admin_token = mint_user_token(&mut engine, &admin, "admin", vec![])
        .unwrap()
        .secret;
    let read_token = mint_user_token(
        &mut engine,
        &member,
        "read-only",
        vec!["objects:read".to_string()],
    )
    .unwrap()
    .secret;
    let write_token = mint_user_token(
        &mut engine,
        &member,
        "write-only",
        vec!["objects:write".to_string()],
    )
    .unwrap()
    .secret;
    let tokens = TokenStore::load(&engine).unwrap();
    let state = AppState::new(engine, tokens, DaemonConfig::default());
    let app = router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (
        format!("http://{addr}"),
        dir,
        admin_token,
        read_token,
        write_token,
    )
}

#[tokio::test]
async fn token_scopes_and_drop_management_are_enforced() {
    let (url, _dir, admin_token, read_token, write_token) = spawn_scoped_server().await;
    let client = reqwest::Client::new();

    let member_drop = client
        .post(format!("{url}/v1/drop-tokens"))
        .bearer_auth(&write_token)
        .json(&serde_json::json!({
            "label": "unauthorized",
            "prefix": "users/someone-else",
            "expires_in_secs": 3600,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(member_drop.status(), reqwest::StatusCode::FORBIDDEN);

    let member_list = client
        .get(format!("{url}/v1/drop-tokens"))
        .bearer_auth(&read_token)
        .send()
        .await
        .unwrap();
    assert_eq!(member_list.status(), reqwest::StatusCode::FORBIDDEN);

    let member_maintenance = client
        .post(format!("{url}/v1/system/gc"))
        .bearer_auth(&write_token)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(member_maintenance.status(), reqwest::StatusCode::FORBIDDEN);

    let admin_drop = client
        .post(format!("{url}/v1/drop-tokens"))
        .bearer_auth(&admin_token)
        .json(&serde_json::json!({
            "label": "admin drop",
            "prefix": "drops/admin",
            "expires_in_secs": 3600,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(admin_drop.status(), reqwest::StatusCode::CREATED);

    let read_only_write = client
        .put(format!("{url}/v1/objects/forbidden.txt"))
        .bearer_auth(&read_token)
        .body("not allowed")
        .send()
        .await
        .unwrap();
    assert_eq!(read_only_write.status(), reqwest::StatusCode::FORBIDDEN);

    let write_only_write = client
        .put(format!("{url}/v1/objects/allowed.txt"))
        .bearer_auth(&write_token)
        .body("allowed")
        .send()
        .await
        .unwrap();
    assert_eq!(write_only_write.status(), reqwest::StatusCode::CREATED);

    let write_only_read = client
        .get(format!("{url}/v1/objects"))
        .bearer_auth(&write_token)
        .send()
        .await
        .unwrap();
    assert_eq!(write_only_read.status(), reqwest::StatusCode::FORBIDDEN);

    let read_only_read = client
        .get(format!("{url}/v1/objects"))
        .bearer_auth(&read_token)
        .send()
        .await
        .unwrap();
    assert_eq!(read_only_read.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn test_magic_drop_web_upload_and_expiry() {
    let (url, state, _dir) = spawn_test_server(true).await;
    let client = reqwest::Client::new();

    // 1. Create a Magic Drop token via API
    let drop_token: lg_daemon::auth::DropToken = client
        .post(format!("{url}/v1/drop-tokens"))
        .json(&serde_json::json!({
            "label": "Summer Trip",
            "prefix": "drops/summer",
            "expires_in_secs": 3600,
            "max_bytes": 10_000_000,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(drop_token.label, "Summer Trip");
    assert_eq!(drop_token.prefix, "drops/summer");
    assert!(drop_token.id.starts_with("drp_"));

    // 2. GET /drop/{token_id} - Verifies HTML page is served
    let page_resp = client
        .get(format!("{url}/drop/{}", drop_token.id))
        .send()
        .await
        .unwrap();
    assert_eq!(page_resp.status(), reqwest::StatusCode::OK);
    let html = page_resp.text().await.unwrap();
    assert!(html.contains("Summer Trip"));
    assert!(html.contains("LocalGarage Magic Drop"));

    // 3. POST /drop/{token_id}/upload?name=photo.jpg - Uploads file
    let sample_image_bytes = vec![255u8; 64 * 1024]; // 64 KB
    let upload_resp = client
        .post(format!(
            "{url}/drop/{}/upload?name=photo.jpg",
            drop_token.id
        ))
        .header("Content-Type", "image/jpeg")
        .body(sample_image_bytes.clone())
        .send()
        .await
        .unwrap();

    assert_eq!(upload_resp.status(), reqwest::StatusCode::CREATED);
    let json: serde_json::Value = upload_resp.json().await.unwrap();
    assert_eq!(json["success"], true);
    assert_eq!(json["name"], "drops/summer/photo.jpg");
    assert_eq!(json["size"], 64 * 1024);

    // 4. Verify object is readable from engine directly
    let mut out = Vec::new();
    let size = state
        .engine()
        .lock()
        .get("drops/summer/photo.jpg", &mut out)
        .unwrap()
        .unwrap();
    assert_eq!(size, 64 * 1024);
    assert_eq!(out, sample_image_bytes);

    // 5. Create an instantly-expired drop token
    let expired_token: lg_daemon::auth::DropToken = client
        .post(format!("{url}/v1/drop-tokens"))
        .json(&serde_json::json!({
            "label": "Expired Drop",
            "prefix": "drops/expired",
            "expires_in_secs": 0,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // GET /drop/{expired} should return 410 GONE
    let expired_get = client
        .get(format!("{url}/drop/{}", expired_token.id))
        .send()
        .await
        .unwrap();
    assert_eq!(expired_get.status(), reqwest::StatusCode::GONE);

    // POST /drop/{expired}/upload should fail with 400 Bad Request
    let expired_post = client
        .post(format!(
            "{url}/drop/{}/upload?name=fail.txt",
            expired_token.id
        ))
        .body(b"data".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(expired_post.status(), reqwest::StatusCode::BAD_REQUEST);

    // 6. Path Traversal protection test: rejecting '..' segments
    let traversal_post = client
        .post(format!(
            "{url}/drop/{}/upload?name=../../escape.txt",
            drop_token.id
        ))
        .body(b"traversal attempt".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(traversal_post.status(), reqwest::StatusCode::BAD_REQUEST);

    // 7. Magic Drop Quota Enforcement: rejecting over-quota upload with 413 Payload Too Large
    let quota_token: lg_daemon::auth::DropToken = client
        .post(format!("{url}/v1/drop-tokens"))
        .json(&serde_json::json!({
            "label": "Strict Quota Drop",
            "prefix": "drops/quota",
            "expires_in_secs": 3600,
            "max_bytes": 1000,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let over_quota_post = client
        .post(format!(
            "{url}/drop/{}/upload?name=too_big.bin",
            quota_token.id
        ))
        .body(vec![0u8; 5000])
        .send()
        .await
        .unwrap();
    assert_eq!(
        over_quota_post.status(),
        reqwest::StatusCode::PAYLOAD_TOO_LARGE
    );
}
