use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State as AxumState;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use lg_core::crypto::MasterKey;
use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{
    create_account, generate_temporary_password, mint, mint_user_token, TokenStore,
};
use lg_daemon::search::EmbedderConfig;
use lg_daemon::{router, AppState, DaemonConfig};
use serde_json::{json, Value};
use tower::ServiceExt;

/// Deterministic 768-dim mock embedder implementing Ollama `/api/embed` and
/// OpenAI `/v1/embeddings` so semantic search tests run offline and fast.
///
/// Axis semantics (in the first 8 Matryoshka dimensions):
/// - dim 0: pets / dog / puppy / cat (and green-heavy synthetic test PNG)
/// - dim 1: documents / receipts / invoice / bill / tax
/// - dim 2: code / rust / programming
async fn spawn_mock_embedder(fail_flag: Arc<AtomicBool>) -> (String, tokio::task::JoinHandle<()>) {
    async fn handle_embed(
        AxumState(fail): AxumState<Arc<AtomicBool>>,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        if fail.load(Ordering::Relaxed) {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "mock embedder offline"})),
            );
        }

        if body["input"].as_str().is_some_and(|s| s.contains("poison")) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "mock embedder cannot embed this"})),
            );
        }

        let mut vec = vec![0.01f32; 768];
        if let Some(images) = body.get("images").and_then(|v| v.as_array()) {
            if let Some(b64) = images.first().and_then(|v| v.as_str()) {
                use base64::Engine as _;
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                    if let Ok(img) = image::load_from_memory(&bytes) {
                        let rgb = img.to_rgb8();
                        let px = rgb.get_pixel(0, 0);
                        // Green test image represents a dog photo; blue represents a receipt scan.
                        if px[1] > px[0] && px[1] > px[2] {
                            vec[0] = 10.0; // pets / dog axis
                        } else {
                            vec[1] = 10.0; // documents / receipts axis
                        }
                    }
                }
            }
        } else if let Some(input) = body.get("input").and_then(|v| v.as_str()) {
            let lower = input.to_ascii_lowercase();
            if lower.contains("dog")
                || lower.contains("puppy")
                || lower.contains("pet")
                || lower.contains("cat")
            {
                vec[0] = 10.0;
            } else if lower.contains("receipt")
                || lower.contains("invoice")
                || lower.contains("bill")
                || lower.contains("tax")
                || lower.contains("document")
            {
                vec[1] = 10.0;
            } else if lower.contains("code")
                || lower.contains("rust")
                || lower.contains("fn main")
                || lower.contains("programming")
            {
                vec[2] = 10.0;
            } else {
                vec[3] = 10.0;
            }
        }

        (StatusCode::OK, Json(json!({ "embeddings": [vec] })))
    }

    let app = Router::new()
        .route("/api/embed", post(handle_embed))
        .with_state(fail_flag);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

fn make_solid_png(r: u8, g: u8, b: u8) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(16, 16, image::Rgb([r, g, b]));
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

async fn send_json(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", format!("Bearer {token}"));
    let req_body = if let Some(val) = body {
        builder = builder.header("Content-Type", "application/json");
        Body::from(val.to_string())
    } else {
        Body::empty()
    };
    let resp = app
        .clone()
        .oneshot(builder.body(req_body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let parsed = if bytes.is_empty() {
        json!(null)
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"raw": String::from_utf8_lossy(&bytes)}))
    };
    (status, parsed)
}

async fn put_bytes(app: &Router, path: &str, token: &str, bytes: Vec<u8>) -> StatusCode {
    let req = Request::builder()
        .method("PUT")
        .uri(format!("/v1/objects/{path}"))
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/octet-stream")
        .body(Body::from(bytes))
        .unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn semantic_search_multimodal_tags_owner_isolation_and_delete_test() {
    let fail = Arc::new(AtomicBool::new(false));
    let (embedder_url, _server) = spawn_mock_embedder(fail.clone()).await;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    init(&root).unwrap();

    let (admin_token, alice_token, bob_token) = {
        let (mut engine, _) =
            Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
        let admin = mint(&mut engine, "admin").unwrap();
        let alice =
            create_account(&mut engine, "alice", "password-alice-123", "member", None).unwrap();
        let bob = create_account(&mut engine, "bob", "password-bob-123", "member", None).unwrap();
        let scopes = vec!["objects:read".to_string(), "objects:write".to_string()];
        let alice_tok = mint_user_token(&mut engine, &alice, "alice-tok", scopes.clone()).unwrap();
        let bob_tok = mint_user_token(&mut engine, &bob, "bob-tok", scopes).unwrap();
        (admin.secret, alice_tok.secret, bob_tok.secret)
    };

    let open_app = |embedder: Option<EmbedderConfig>, key: Option<MasterKey>| {
        let (engine, _) = Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
        let tokens = TokenStore::load(&engine).unwrap();
        let config = DaemonConfig {
            embedder,
            encryption_key: key,
            ..DaemonConfig::default()
        };
        router(AppState::new(engine, tokens, config))
    };

    let app = open_app(Some(EmbedderConfig::new(embedder_url.clone())), None);

    // Upload multimodal content under Alice (opaque filenames that don't contain search terms!)
    assert_eq!(
        put_bytes(
            &app,
            "photos/IMG_0042.png",
            &alice_token,
            make_solid_png(20, 220, 30)
        )
        .await,
        StatusCode::CREATED
    );
    assert_eq!(
        put_bytes(
            &app,
            "scans/file_99.txt",
            &alice_token,
            b"Total tax invoice receipt #1024 paid in full".to_vec(),
        )
        .await,
        StatusCode::CREATED
    );
    // Upload Bob's dog photo (identical bytes -> deduped content_hash, must stay isolated!)
    assert_eq!(
        put_bytes(
            &app,
            "bob_only/secret_pet.png",
            &bob_token,
            make_solid_png(20, 220, 30)
        )
        .await,
        StatusCode::CREATED
    );

    // Trigger synchronous indexing batch via admin endpoint
    let (status, reindex) = send_json(
        &app,
        "POST",
        "/v1/search/reindex",
        &admin_token,
        Some(json!({"sync_batch": 16})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reindex}");
    assert_eq!(reindex["status"]["active"], true);
    assert_eq!(reindex["status"]["dim"], 256);
    assert_eq!(reindex["status"]["indexed_count"], 2); // 2 distinct content hashes!
    assert_eq!(reindex["status"]["pending_count"], 0);

    // 1. Semantic search for "dog" finds Alice's opaque-named IMG_0042.png and NEVER leaks Bob's file.
    let (status, results) = send_json(
        &app,
        "GET",
        "/v1/objects?q=dog&mode=hybrid",
        &alice_token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{results}");
    assert_eq!(results["search_mode"], "hybrid");
    let names: Vec<&str> = results["names"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(names, vec!["photos/IMG_0042.png"]);
    assert!(results["objects"][0]["score"].as_f64().unwrap() > 0.9);
    let tags: Vec<&str> = results["objects"][0]["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(tags.contains(&"pets"), "expected pets tag, got {tags:?}");

    // 2. Smart filter chip (?tag=receipts) returns Alice's receipt without calling embedder.
    let (status, receipt_res) =
        send_json(&app, "GET", "/v1/objects?tag=receipts", &alice_token, None).await;
    assert_eq!(status, StatusCode::OK, "{receipt_res}");
    assert_eq!(receipt_res["names"], json!(["scans/file_99.txt"]));

    // 3. Graceful degradation when embedder goes offline: hybrid falls back to lexical, semantic returns 503.
    fail.store(true, Ordering::Relaxed);
    let (status, fallback) = send_json(
        &app,
        "GET",
        "/v1/objects?q=IMG_0042&mode=hybrid",
        &alice_token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fallback}");
    assert_eq!(fallback["search_mode"], "lexical");
    assert_eq!(fallback["names"], json!(["photos/IMG_0042.png"]));

    let (status, _) = send_json(
        &app,
        "GET",
        "/v1/objects?q=dog&mode=semantic",
        &alice_token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    fail.store(false, Ordering::Relaxed);

    // 4. Encrypted vault safety guard: disabled by default unless allow_encrypted = true.
    let key = MasterKey::from_raw([7u8; 32]);
    drop(app);
    let enc_app = open_app(Some(EmbedderConfig::new(embedder_url.clone())), Some(key));
    let (status, enc_status) =
        send_json(&enc_app, "GET", "/v1/search/status", &alice_token, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(enc_status["enabled"], true);
    assert_eq!(enc_status["active"], false);
    assert_eq!(enc_status["encrypted_blocked"], true);
    drop(enc_app);

    // 5. The Delete Test: wipe index.db -> restart -> all objects intact, embeddings rebuild cleanly!
    std::fs::remove_file(root.join("index.db")).unwrap();
    let _ = std::fs::remove_file(root.join("index.db-wal"));
    let _ = std::fs::remove_file(root.join("index.db-shm"));

    let rebuilt_app = open_app(Some(EmbedderConfig::new(embedder_url.clone())), None);
    let (status, before_reindex) =
        send_json(&rebuilt_app, "GET", "/v1/search/status", &alice_token, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(before_reindex["total_count"], 2);
    assert_eq!(before_reindex["indexed_count"], 0);

    let (status, after_reindex) = send_json(
        &rebuilt_app,
        "POST",
        "/v1/search/reindex",
        &admin_token,
        Some(json!({"sync_batch": 16})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{after_reindex}");
    assert_eq!(after_reindex["status"]["indexed_count"], 2);

    let (status, post_rebuild_search) = send_json(
        &rebuilt_app,
        "GET",
        "/v1/objects?q=invoice&mode=semantic",
        &alice_token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(post_rebuild_search["names"], json!(["scans/file_99.txt"]));
}

/// The status once counted every account's files for everyone, and listed the
/// smart tags and the last error of files the caller cannot open.
#[tokio::test]
async fn the_status_tells_members_only_about_their_own_files() {
    let (embedder_url, _server) = spawn_mock_embedder(Arc::new(AtomicBool::new(false))).await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    init(&root).unwrap();
    let (mut engine, _) = Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
    let admin = mint(&mut engine, "admin").unwrap().secret;
    let mut member = |name: &str| {
        let password = generate_temporary_password().unwrap();
        let account = create_account(&mut engine, name, &password, "member", None).unwrap();
        let scopes = vec!["objects:read".to_string(), "objects:write".to_string()];
        mint_user_token(&mut engine, &account, name, scopes)
            .unwrap()
            .secret
    };
    let (alice, bob, carol) = (member("alice"), member("bob"), member("carol"));
    let tokens = TokenStore::load(&engine).unwrap();
    let config = DaemonConfig {
        embedder: Some(EmbedderConfig::new(embedder_url)),
        ..DaemonConfig::default()
    };
    let app = router(AppState::new(engine, tokens, config));

    for (token, name, text) in [
        (&alice, "a.txt", "tax invoice"),
        (&alice, "b.txt", "my dog"),
        (&bob, "c.txt", "my dog"),
    ] {
        let status = put_bytes(&app, name, token, text.as_bytes().to_vec()).await;
        assert_eq!(status, StatusCode::CREATED, "{name}");
    }
    let reindex = || Some(json!({"sync_batch": 16}));
    let (status, _) = send_json(&app, "POST", "/v1/search/reindex", &admin, reindex()).await;
    assert_eq!(status, StatusCode::OK);
    // Alice's next file is one the embedder rejects, so it stays pending.
    let status = put_bytes(&app, "d.txt", &alice, b"poison".to_vec()).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = send_json(&app, "POST", "/v1/search/reindex", &admin, reindex()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);

    let everything = json!(["documents", "pets", "receipts"]);
    for (who, token, counts, tags, sees_error) in [
        ("admin", &admin, [2, 3, 1], everything.clone(), true),
        ("alice", &alice, [2, 3, 1], everything, false),
        ("bob", &bob, [1, 1, 0], json!(["pets"]), false),
        ("carol", &carol, [0, 0, 0], json!([]), false),
    ] {
        let (_, status) = send_json(&app, "GET", "/v1/search/status", token, None).await;
        let seen = ["indexed_count", "total_count", "pending_count"].map(|key| &status[key]);
        assert_eq!(json!(seen), json!(counts), "{who}: {status}");
        assert_eq!(status["available_tags"], tags, "{who}");
        assert_eq!(status["last_error"].is_string(), sees_error, "{who}");
    }
}

/// Search once stopped after 20,000 files, so anything later in the alphabet
/// could not be found, not even by its exact name.
#[tokio::test]
async fn a_large_library_is_searched_to_the_end() {
    let (embedder_url, _server) = spawn_mock_embedder(Arc::new(AtomicBool::new(false))).await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    init(&root).unwrap();
    let (mut engine, _) = Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
    let token = mint(&mut engine, "admin").unwrap().secret;
    engine.begin_group().unwrap();
    for i in 0..20_001 {
        engine.put(&format!("a/{i:05}.bin"), &b"x"[..]).unwrap();
    }
    engine.finish_group().unwrap();
    let tokens = TokenStore::load(&engine).unwrap();
    let config = DaemonConfig {
        embedder: Some(EmbedderConfig::new(embedder_url)),
        ..DaemonConfig::default()
    };
    let app = router(AppState::new(engine, tokens, config));
    let status = put_bytes(&app, "zz-last.txt", &token, b"my dog".to_vec()).await;
    assert_eq!(status, StatusCode::CREATED);
    let body = Some(json!({"sync_batch": 2}));
    let (_, res) = send_json(&app, "POST", "/v1/search/reindex", &token, body).await;
    assert_eq!(res["indexed_now"], 2, "{res}");

    for query in [
        "q=zz-last&mode=hybrid",
        "q=puppy&mode=hybrid",
        "q=puppy&mode=semantic",
        "tag=pets",
    ] {
        let uri = format!("/v1/objects?{query}");
        let (_, found) = send_json(&app, "GET", &uri, &token, None).await;
        assert_eq!(found["names"], json!(["zz-last.txt"]), "{query}");
        assert_eq!(found["objects"][0]["tags"], json!(["pets"]), "{query}");
    }

    // A smart tag alone gives nothing to rank by, so the order asked for counts.
    let status = put_bytes(&app, "zzz-later.txt", &token, b"her dog".to_vec()).await;
    assert_eq!(status, StatusCode::CREATED);
    let body = Some(json!({"sync_batch": 2}));
    send_json(&app, "POST", "/v1/search/reindex", &token, body).await;
    for (query, first) in [("", "zz-last.txt"), ("&sort=newest", "zzz-later.txt")] {
        let uri = format!("/v1/objects?tag=pets&limit=1{query}");
        let (_, found) = send_json(&app, "GET", &uri, &token, None).await;
        assert_eq!(found["names"], json!([first]), "{query}");
    }
}

/// The background indexer continues at once only when a batch ended early, and
/// stops for new uploads when its time is up.
#[tokio::test]
async fn an_indexing_batch_is_bounded_by_count_and_time() {
    use lg_daemon::retry::Progress;
    use std::time::Duration;

    let (embedder_url, _server) = spawn_mock_embedder(Arc::new(AtomicBool::new(false))).await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    init(&root).unwrap();
    let (mut engine, _) = Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
    for name in ["a.txt", "b.txt", "c.txt"] {
        engine.put(name, name.as_bytes()).unwrap();
    }
    let tokens = TokenStore::load(&engine).unwrap();
    let config = DaemonConfig {
        embedder: Some(EmbedderConfig::new(embedder_url)),
        ..DaemonConfig::default()
    };
    let state = AppState::new(engine, tokens, config);

    let progress = |done, more| Ok(Progress { done, more });
    let run = |limit, time| state.search().index_pending_batch(&state, limit, time);
    assert_eq!(run(2, Some(Duration::ZERO)).await, progress(0, true));
    assert_eq!(run(2, None).await, progress(2, true));
    assert_eq!(
        run(2, Some(Duration::from_secs(60))).await,
        progress(1, false)
    );
    assert_eq!(run(2, None).await, progress(0, false));
}

/// A file the embedder always rejects is retried after the others, so it
/// cannot keep them from being indexed.
#[tokio::test]
async fn a_file_that_always_fails_does_not_block_the_others() {
    let (embedder_url, _server) = spawn_mock_embedder(Arc::new(AtomicBool::new(false))).await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    init(&root).unwrap();
    let (mut engine, _) = Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
    let token = mint(&mut engine, "admin").unwrap().secret;
    let tokens = TokenStore::load(&engine).unwrap();
    let config = DaemonConfig {
        embedder: Some(EmbedderConfig::new(embedder_url)),
        ..DaemonConfig::default()
    };
    let app = router(AppState::new(engine, tokens, config));

    // The rejected files are the newest, so they are tried first.
    for (name, text) in [
        ("old.txt", "holiday plans"),
        ("a.txt", "poison a"),
        ("b.txt", "poison b"),
    ] {
        let status = put_bytes(&app, name, &token, text.as_bytes().to_vec()).await;
        assert_eq!(status, StatusCode::CREATED, "{name}");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let mut results = Vec::new();
    for _ in 0..4 {
        let body = Some(json!({"sync_batch": 1}));
        let (status, _) = send_json(&app, "POST", "/v1/search/reindex", &token, body).await;
        results.push(status.as_u16());
    }
    assert_eq!(results, [502, 502, 200, 502]);
    let (_, status) = send_json(&app, "GET", "/v1/search/status", &token, None).await;
    assert_eq!(
        (&status["indexed_count"], &status["pending_count"]),
        (&json!(1), &json!(2)),
        "{status}"
    );
}

/// Files the embedder cannot read must not get a vector made from their
/// filename, must still be found by filename, and must not stay pending.
#[tokio::test]
async fn unreadable_files_are_found_by_name_but_never_by_meaning() {
    let (embedder_url, _server) = spawn_mock_embedder(Arc::new(AtomicBool::new(false))).await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    init(&root).unwrap();
    let (mut engine, _) = Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
    let token = mint(&mut engine, "admin").unwrap().secret;
    let tokens = TokenStore::load(&engine).unwrap();
    let config = DaemonConfig {
        embedder: Some(EmbedderConfig::new(embedder_url)),
        ..DaemonConfig::default()
    };
    let app = router(AppState::new(engine, tokens, config));

    let photo = make_solid_png(20, 220, 30);
    for (name, bytes) in [
        ("IMG_0042.png", photo),
        ("dog_backup.bin", vec![0xff, 0x00, 0x7f]),
        ("dog_broken.png", b"not really a png".to_vec()),
        ("dog_blank.txt", b"  ".to_vec()),
    ] {
        let status = put_bytes(&app, name, &token, bytes).await;
        assert_eq!(status, StatusCode::CREATED, "{name}");
    }

    // One object per batch: a file with nothing to embed must leave the queue
    // instead of being picked again ahead of the others.
    let mut last = json!(null);
    for _ in 0..4 {
        let body = Some(json!({"sync_batch": 1}));
        let (status, res) = send_json(&app, "POST", "/v1/search/reindex", &token, body).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["indexed_now"], 1, "{res}");
        last = res;
    }
    assert_eq!(last["status"]["pending_count"], 0, "{last}");

    // "dog" is in three filenames, but only the photo's content is a dog.
    let uri = "/v1/objects?q=dog&mode=semantic";
    let (_, semantic) = send_json(&app, "GET", uri, &token, None).await;
    assert_eq!(semantic["names"], json!(["IMG_0042.png"]));
    let (_, tagged) = send_json(&app, "GET", "/v1/objects?tag=pets", &token, None).await;
    assert_eq!(tagged["names"], json!(["IMG_0042.png"]));

    let uri = "/v1/objects?q=dog&mode=hybrid";
    let (_, hybrid) = send_json(&app, "GET", uri, &token, None).await;
    let objects = hybrid["objects"].as_array().unwrap();
    assert_eq!(objects.len(), 4, "{hybrid}");
    for object in objects {
        let has_score = object.get("score").is_some_and(|s| !s.is_null());
        assert_eq!(has_score, object["name"] == "IMG_0042.png", "{object}");
    }
}
