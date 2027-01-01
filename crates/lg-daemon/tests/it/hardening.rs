//! Regression coverage for quota admission and interrupted upload boundaries.

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{create_account, mint_drop_token, mint_user_token, TokenStore};
use lg_daemon::{router, AppState, DaemonConfig};
use serde_json::{json, Value};
use std::io;
use std::time::Duration;
use tower::ServiceExt;

struct Harness {
    _tmp: tempfile::TempDir,
    state: AppState,
    app: axum::Router,
    alice: String,
    bob: String,
    drop_id: String,
}

fn harness(quota: Option<u64>, max_object: u64, encrypted: bool) -> Harness {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    let key = encrypted.then(|| lg_core::crypto::MasterKey::from_raw([17; 32]));
    let engine_config = EngineConfig {
        free_bytes_floor: 0,
        free_fraction_floor: 0.0,
        ..EngineConfig::default()
    };
    let (mut engine, _) = Engine::open(tmp.path(), PlatformDurability, engine_config).unwrap();
    let alice =
        create_account(&mut engine, "alice", "test-password-alice", "member", quota).unwrap();
    let bob = create_account(&mut engine, "bob", "test-password-bob", "member", quota).unwrap();
    let scopes = vec!["objects:read".to_string(), "objects:write".to_string()];
    let alice_token = mint_user_token(&mut engine, &alice, "alice", scopes.clone())
        .unwrap()
        .secret;
    let bob_token = mint_user_token(&mut engine, &bob, "bob", scopes)
        .unwrap()
        .secret;
    let drop = mint_drop_token(&mut engine, "test", "drops/test", 3600, Some(100)).unwrap();
    let tokens = TokenStore::load(&engine).unwrap();
    let state = AppState::new(
        engine,
        tokens,
        DaemonConfig {
            max_object_bytes: max_object,
            encryption_key: key,
            ..DaemonConfig::default()
        },
    );
    Harness {
        _tmp: tmp,
        app: router(state.clone()),
        state,
        alice: alice_token,
        bob: bob_token,
        drop_id: drop.id,
    }
}

fn request(
    token: &str,
    method: &str,
    path: &str,
    body: Body,
    length: Option<u64>,
    key: Option<&str>,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if !token.is_empty() {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    if let Some(length) = length {
        builder = builder.header("content-length", length);
    }
    if let Some(key) = key {
        builder = builder.header("x-lg-idempotency-key", key);
    }
    builder.body(body).unwrap()
}

async fn send(app: &axum::Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn put(
    h: &Harness,
    token: &str,
    name: &str,
    size: usize,
    key: Option<&str>,
) -> (StatusCode, Value) {
    send(
        &h.app,
        request(
            token,
            "PUT",
            &format!("/v1/objects/{name}"),
            Body::from(vec![42; size]),
            Some(size as u64),
            key,
        ),
    )
    .await
}

fn usage(h: &Harness) -> u64 {
    h.state
        .reader()
        .list_details("users/", None, 100)
        .unwrap()
        .iter()
        .map(|head| head.size)
        .sum()
}

#[tokio::test]
async fn replacement_and_retries_fit_a_full_quota_but_restores_cannot_exceed_it() {
    let h = harness(Some(100), 1_000_000, false);
    assert_eq!(
        put(&h, &h.alice, "same", 100, Some("retry")).await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        put(&h, &h.alice, "same", 100, Some("retry")).await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        put(&h, &h.alice, "same", 60, None).await.0,
        StatusCode::CREATED
    );
    assert_eq!(usage(&h), 60);
    assert_eq!(
        send(
            &h.app,
            request(
                &h.alice,
                "DELETE",
                "/v1/objects/same",
                Body::empty(),
                None,
                None
            )
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put(&h, &h.alice, "other", 60, None).await.0,
        StatusCode::CREATED
    );
    for (path, body) in [
        ("/v1/trash/restore", json!({"name":"same"})),
        ("/v1/trash/restore-all", json!({})),
    ] {
        assert_eq!(
            send(
                &h.app,
                request(
                    &h.alice,
                    "POST",
                    path,
                    Body::from(body.to_string()),
                    None,
                    None
                )
            )
            .await
            .0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(usage(&h), 60);
    }
    assert_eq!(
        put(&h, &h.alice, "other", 40, None).await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        send(
            &h.app,
            request(
                &h.alice,
                "POST",
                "/v1/trash/restore",
                Body::from(json!({"name":"same"}).to_string()),
                None,
                None
            )
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(usage(&h), 100);
}

/// Each replacement fits after crediting its old version. Both uploads are
/// admitted to stream. Their combined growth exceeds the quota, so the second
/// commit must see the first one's usage and refuse the replacement.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_uploads_share_one_atomic_quota_admission() {
    let h = harness(Some(100), 1_000_000, false);
    for name in ["first", "second"] {
        assert_eq!(
            put(&h, &h.alice, name, 30, None).await.0,
            StatusCode::CREATED
        );
    }
    let mut bodies = Vec::new();
    let mut uploads = Vec::new();
    for name in ["first", "second"] {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(1);
        let upload = request(
            &h.alice,
            "PUT",
            &format!("/v1/objects/{name}"),
            Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx)),
            Some(60),
            None,
        );
        let app = h.app.clone();
        uploads.push(tokio::spawn(async move { send(&app, upload).await }));
        bodies.push(tx);
    }

    // Both are admitted, and waiting for their bytes, before either commits.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let health = request("", "GET", "/v1/health", Body::empty(), None, None);
            if send(&h.app, health).await.1["uploads_in_flight"] == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("both uploads should be admitted");

    for (byte, tx) in bodies.into_iter().enumerate() {
        tx.send(Ok(Bytes::from(vec![byte as u8; 60])))
            .await
            .unwrap();
    }
    let mut statuses = Vec::new();
    for upload in uploads {
        statuses.push(upload.await.unwrap().0);
    }
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::CREATED, StatusCode::PAYLOAD_TOO_LARGE],
        "exactly one of two uploads that together exceed the quota commits"
    );
    assert_eq!(usage(&h), 90);
}

#[tokio::test]
async fn bulk_restore_admits_the_whole_result_or_restores_nothing() {
    let h = harness(Some(100), 1_000_000, false);
    for (name, size) in [("a", 60), ("b", 40)] {
        assert_eq!(
            put(&h, &h.alice, name, size, None).await.0,
            StatusCode::CREATED
        );
        assert_eq!(
            send(
                &h.app,
                request(
                    &h.alice,
                    "DELETE",
                    &format!("/v1/objects/{name}"),
                    Body::empty(),
                    None,
                    None
                )
            )
            .await
            .0,
            StatusCode::NO_CONTENT
        );
    }
    assert_eq!(
        put(&h, &h.alice, "current", 40, None).await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        send(
            &h.app,
            request(
                &h.alice,
                "POST",
                "/v1/trash/restore-all",
                Body::empty(),
                None,
                None
            )
        )
        .await
        .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    for name in ["a", "b"] {
        assert_eq!(
            send(
                &h.app,
                request(
                    &h.alice,
                    "HEAD",
                    &format!("/v1/objects/{name}"),
                    Body::empty(),
                    None,
                    None
                )
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(usage(&h), 40);
}

#[tokio::test]
async fn rejected_admission_and_completed_retries_do_not_wait_for_body_bytes() {
    let h = harness(Some(100), 1_000_000, false);
    assert_eq!(
        put(&h, &h.alice, "retry", 60, Some("key")).await.0,
        StatusCode::CREATED
    );
    for (name, length, key, expected) in [
        ("over", Some(50), None, StatusCode::PAYLOAD_TOO_LARGE),
        ("unknown", None, None, StatusCode::LENGTH_REQUIRED),
        ("retry", Some(60), Some("key"), StatusCode::CREATED),
    ] {
        let (_tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(1);
        let pending_body = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx));
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            send(
                &h.app,
                request(
                    &h.alice,
                    "PUT",
                    &format!("/v1/objects/{name}"),
                    pending_body,
                    length,
                    key,
                ),
            ),
        )
        .await
        .unwrap();
        assert_eq!(result.0, expected);
    }
    assert_eq!(usage(&h), 60);
}

#[tokio::test]
async fn idempotency_keys_are_scoped_to_the_owner_and_object_name() {
    let h = harness(None, 1_000_000, false);
    let alice = put(&h, &h.alice, "file", 60, Some("shared-key")).await;
    let bob = put(&h, &h.bob, "file", 30, Some("shared-key")).await;
    let other = put(&h, &h.alice, "other", 20, Some("shared-key")).await;
    assert_eq!(bob.0, StatusCode::CREATED);
    assert_eq!(bob.1["size"], 30);
    assert_ne!(alice.1["object_id"], bob.1["object_id"]);
    assert_ne!(alice.1["object_id"], other.1["object_id"]);
    assert_eq!(
        put(&h, &h.bob, "file", 70, Some("shared-key")).await.1["object_id"],
        bob.1["object_id"]
    );
    assert_eq!(
        send(
            &h.app,
            request(&h.bob, "GET", "/v1/objects/file", Body::empty(), None, None)
        )
        .await
        .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn failed_drop_frames_release_only_their_own_reservations() {
    let h = harness(None, 1_000_000, false);
    let path = format!("/drop/{}/upload", h.drop_id);
    assert_eq!(
        send(
            &h.app,
            request(
                "",
                "POST",
                &(path.clone() + "?name=first"),
                Body::from(vec![1; 80]),
                Some(80),
                None
            )
        )
        .await
        .0,
        StatusCode::CREATED
    );
    for chunks in [vec![30], vec![10, 20]] {
        let stream = tokio_stream::iter(
            chunks
                .into_iter()
                .map(|size| Ok::<Bytes, io::Error>(Bytes::from(vec![2; size]))),
        );
        assert_eq!(
            send(
                &h.app,
                request(
                    "",
                    "POST",
                    &(path.clone() + "?name=rejected"),
                    Body::from_stream(stream),
                    None,
                    None
                )
            )
            .await
            .0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(
            h.state
                .tokens()
                .read()
                .get_drop_token(&h.drop_id)
                .unwrap()
                .bytes_uploaded,
            80
        );
    }
    assert_eq!(
        send(
            &h.app,
            request(
                "",
                "POST",
                &(path.clone() + "?name=over"),
                Body::from(vec![3; 40]),
                Some(40),
                None
            )
        )
        .await
        .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        send(
            &h.app,
            request(
                "",
                "POST",
                &(path + "?name=last"),
                Body::from(vec![3; 20]),
                Some(20),
                None
            )
        )
        .await
        .0,
        StatusCode::CREATED
    );
    assert_eq!(
        h.state.engine().lock().quota_usage(&h.drop_id).unwrap(),
        100
    );
}

#[tokio::test]
async fn resumable_uploads_enforce_total_size_during_staging_and_commit() {
    let h = harness(None, 64, false);
    let created = send(
        &h.app,
        request(
            &h.alice,
            "POST",
            "/v1/uploads/sessions",
            Body::from(r#"{"name":"large"}"#),
            None,
            None,
        ),
    )
    .await;
    let id = created.1["session_id"].as_str().unwrap();
    let chunk_path = format!("/v1/uploads/sessions/{id}/chunks/");
    assert_eq!(
        send(
            &h.app,
            request(
                &h.alice,
                "PUT",
                &(chunk_path.clone() + "0"),
                Body::from(vec![6; 40]),
                Some(40),
                None
            )
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        send(
            &h.app,
            request(
                &h.alice,
                "PUT",
                &(chunk_path + "1"),
                Body::from(vec![6; 40]),
                Some(40),
                None
            )
        )
        .await
        .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    // A pre-existing session may have been staged before lowering the limit.
    h.state
        .engine()
        .lock()
        .stage_upload_chunk(id, 1, &vec![6; 40][..])
        .unwrap();
    assert_eq!(
        send(
            &h.app,
            request(
                &h.alice,
                "POST",
                &format!("/v1/uploads/sessions/{id}/commit"),
                Body::empty(),
                None,
                None
            )
        )
        .await
        .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(usage(&h), 0);
}

#[tokio::test]
async fn encrypted_sessions_use_plaintext_quota_and_allow_chunk_replacement() {
    let h = harness(Some(40), 100_000, true);
    let created = send(
        &h.app,
        request(
            &h.alice,
            "POST",
            "/v1/uploads/sessions",
            Body::from(r#"{"name":"encrypted"}"#),
            None,
            None,
        ),
    )
    .await;
    let id = created.1["session_id"].as_str().unwrap();
    for size in [30, 40] {
        assert_eq!(
            send(
                &h.app,
                request(
                    &h.alice,
                    "PUT",
                    &format!("/v1/uploads/sessions/{id}/chunks/0"),
                    Body::from(vec![7; size]),
                    Some(size as u64),
                    None
                )
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    assert_eq!(h.state.engine().lock().upload_session_size(id).unwrap(), 40);
    let committed = send(
        &h.app,
        request(
            &h.alice,
            "POST",
            &format!("/v1/uploads/sessions/{id}/commit"),
            Body::empty(),
            None,
            None,
        ),
    )
    .await;
    assert_eq!(committed.0, StatusCode::CREATED);
    assert_eq!(committed.1["size"], 40);
}

#[tokio::test]
async fn incomplete_or_misdeclared_bodies_never_commit() {
    let h = harness(Some(100), 1_000_000, false);
    for actual in [10, 30] {
        assert_ne!(
            send(
                &h.app,
                request(
                    &h.alice,
                    "PUT",
                    "/v1/objects/incomplete",
                    Body::from(vec![9; actual]),
                    Some(20),
                    None
                )
            )
            .await
            .0,
            StatusCode::CREATED
        );
        assert_eq!(usage(&h), 0);
    }
    let broken = Body::from_stream(tokio_stream::iter([
        Ok(Bytes::from(vec![8; 10])),
        Err(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "disconnected",
        )),
    ]));
    assert_ne!(
        send(
            &h.app,
            request(
                &h.alice,
                "PUT",
                "/v1/objects/incomplete",
                broken,
                Some(20),
                None
            )
        )
        .await
        .0,
        StatusCode::CREATED
    );
    assert_eq!(usage(&h), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_handler_cannot_commit_a_partial_upload() {
    let h = harness(None, 1_000_000, false);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(1);
    let upload = request(
        &h.alice,
        "PUT",
        "/v1/objects/cancelled",
        Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx)),
        None,
        None,
    );
    let app = h.app.clone();
    let task = tokio::spawn(async move { send(&app, upload).await });
    let engine = h.state.engine();
    // Staging runs without the engine lock; the upload's session shows it has
    // been admitted and is streaming.
    let open_sessions = || engine.lock().sessions().map(|s| s.len()).unwrap_or(0);
    tokio::time::timeout(Duration::from_secs(5), async {
        while open_sessions() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    tx.send(Ok(Bytes::from(vec![11; 7000]))).await.unwrap();
    // The producer cannot finish while the stream sender remains alive.
    tokio::task::yield_now().await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    // The staging side sees the producer vanish and abandons the session.
    tokio::time::timeout(Duration::from_secs(5), async {
        while open_sessions() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(usage(&h), 0);
    assert_eq!(
        send(
            &h.app,
            request(
                &h.alice,
                "HEAD",
                "/v1/objects/cancelled",
                Body::empty(),
                None,
                None
            )
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_drop_upload_releases_its_reservation() {
    let h = harness(None, 1_000_000, false);
    let path = format!("/drop/{}/upload", h.drop_id);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(1);
    tx.try_send(Ok(Bytes::from_static(b"partial"))).unwrap();
    let upload = request(
        "",
        "POST",
        &(path.clone() + "?name=cancelled"),
        Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx)),
        Some(80),
        None,
    );
    let app = h.app.clone();
    let task = tokio::spawn(async move { send(&app, upload).await });
    // The channel was full. Capacity returns only once the handler has
    // reserved its 80 bytes and started consuming the still-open body.
    drop(
        tokio::time::timeout(Duration::from_secs(5), tx.reserve())
            .await
            .unwrap()
            .unwrap(),
    );
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(
        send(
            &h.app,
            request(
                "",
                "POST",
                &(path + "?name=complete"),
                Body::from(vec![3; 100]),
                Some(100),
                None
            )
        )
        .await
        .0,
        StatusCode::CREATED
    );
    assert!(h
        .state
        .engine()
        .lock()
        .head("drops/test/cancelled")
        .unwrap()
        .is_none());
}

/// Upload bytes stream without the engine lock. A client that stalls mid-body
/// must not delay anybody else's writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_upload_does_not_block_other_writes() {
    let h = harness(None, 1_000_000, false);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(1);
    let stalled = request(
        &h.alice,
        "PUT",
        "/v1/objects/stalled",
        Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx)),
        None,
        None,
    );
    let app = h.app.clone();
    let stalled_task = tokio::spawn(async move { send(&app, stalled).await });
    tx.send(Ok(Bytes::from(vec![1; 9000]))).await.unwrap();

    let engine = h.state.engine();
    tokio::time::timeout(Duration::from_secs(5), async {
        while engine.lock().sessions().map(|s| s.len()).unwrap_or(0) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // The stalled body is still open; an unrelated write completes anyway.
    let status = tokio::time::timeout(
        Duration::from_secs(10),
        send(
            &h.app,
            request(
                &h.alice,
                "PUT",
                "/v1/objects/unblocked",
                Body::from(vec![2; 9000]),
                Some(9000),
                None,
            ),
        ),
    )
    .await
    .expect("a concurrent write must not wait for the stalled upload")
    .0;
    assert_eq!(status, StatusCode::CREATED);

    drop(tx);
    let _ = stalled_task.await;
}

/// Dashboards ask for diagnostics as soon as they open. That must not read the
/// whole library, and it must not call payloads healthy that nobody looked at.
#[tokio::test]
async fn diagnostics_report_the_last_scrub_and_never_start_one() {
    let h = harness(None, 1 << 20, false);
    assert_eq!(
        put(&h, &h.alice, "photo.jpg", 9000, None).await.0,
        StatusCode::CREATED
    );
    let snapshot = || {
        let state = h.state.clone();
        async move {
            tokio::task::spawn_blocking(move || lg_daemon::diagnostics::collect(&state))
                .await
                .unwrap()
                .unwrap()
        }
    };
    let before = snapshot().await;
    assert_eq!(before.last_scrub_unix_ms, None);
    assert_eq!(before.loose_blobs_checked, 0);

    let state = h.state.clone();
    tokio::task::spawn_blocking(move || lg_daemon::scrub::run(&state, None))
        .await
        .unwrap()
        .unwrap();
    h.state.cache().invalidate_diagnostics();
    let after = snapshot().await;
    assert!(after.last_scrub_unix_ms.is_some());
    assert!(after.loose_blobs_checked >= 1);

    // A restart neither forgets the result nor the schedule.
    let root = h._tmp.path().to_path_buf();
    let Harness {
        _tmp, state, app, ..
    } = h;
    drop((app, state));
    let (engine, _) = Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
    let tokens = TokenStore::load(&engine).unwrap();
    let state = AppState::new(engine, tokens, DaemonConfig::default());
    assert_eq!(
        state
            .cache()
            .last_scrub()
            .map(|last| last.finished_at_unix_ms),
        after.last_scrub_unix_ms
    );
}

// ---- overwritten versions ----

async fn call(
    h: &Harness,
    token: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let body = match body {
        Value::Null => Body::empty(),
        body => Body::from(body.to_string()),
    };
    send(&h.app, request(token, method, path, body, None, None)).await
}

async fn get_bytes(h: &Harness, token: &str, path: &str) -> (StatusCode, Vec<u8>) {
    let request = request(token, "GET", path, Body::empty(), None, None);
    let response = h.app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, bytes.to_vec())
}

async fn put_bytes(h: &Harness, token: &str, name: &str, bytes: &[u8]) {
    let path = format!("/v1/objects/{name}");
    let length = Some(bytes.len() as u64);
    let body = Body::from(bytes.to_vec());
    let (code, body) = send(&h.app, request(token, "PUT", &path, body, length, None)).await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn an_account_gets_an_overwritten_file_back() {
    for encrypted in [false, true] {
        let h = harness(None, 1_000_000, encrypted);
        for text in ["first draft", "second draft", "ruined"] {
            put_bytes(&h, &h.alice, "essay.txt", text.as_bytes()).await;
        }
        let list = "/v1/versions?name=essay.txt";
        let (code, listing) = call(&h, &h.alice, "GET", list, Value::Null).await;
        assert_eq!(code, StatusCode::OK, "{listing}");
        let versions = listing["versions"].as_array().unwrap();
        let numbers: Vec<_> = versions.iter().map(|v| v["version"].as_u64()).collect();
        assert_eq!(numbers, [Some(3), Some(2), Some(1)]);
        assert_eq!(versions[0]["current"], true);
        assert!(versions[0]["expires_at_unix_ms"].is_null());
        assert_eq!(
            versions[1]["expires_at_unix_ms"].as_u64().unwrap()
                - versions[1]["superseded_at_unix_ms"].as_u64().unwrap(),
            30 * 24 * 60 * 60 * 1000
        );
        let (_, page) = call(
            &h,
            &h.alice,
            "GET",
            "/v1/versions?name=essay.txt&limit=1",
            Value::Null,
        )
        .await;
        assert_eq!(page["next_before"], 2);
        let (_, page) = call(
            &h,
            &h.alice,
            "GET",
            "/v1/versions?name=essay.txt&before=2",
            Value::Null,
        )
        .await;
        assert_eq!(page["versions"][0]["version"], 1);
        assert_eq!(page["versions"].as_array().unwrap().len(), 1);

        let old = "/v1/objects/essay.txt?version=2";
        assert_eq!(
            get_bytes(&h, &h.alice, old).await,
            (StatusCode::OK, b"second draft".to_vec())
        );
        let missing = "/v1/objects/essay.txt?version=9";
        assert_eq!(
            get_bytes(&h, &h.alice, missing).await.0,
            StatusCode::NOT_FOUND
        );

        // Nobody else can see or touch them.
        put_bytes(&h, &h.bob, "essay.txt", b"mine").await;
        let (_, bobs) = call(&h, &h.bob, "GET", list, Value::Null).await;
        assert_eq!(bobs["versions"].as_array().unwrap().len(), 1);
        let wanted = json!({ "name": "essay.txt", "version": 2 });
        for (route, token, expected) in [
            ("/v1/versions/restore", &h.bob, StatusCode::NOT_FOUND),
            ("/v1/versions/purge", &h.bob, StatusCode::NOT_FOUND),
            ("/v1/versions/restore", &h.alice, StatusCode::CREATED),
        ] {
            let (code, body) = call(&h, token, "POST", route, wanted.clone()).await;
            assert_eq!(code, expected, "{route}: {body}");
        }
        assert_eq!(
            get_bytes(&h, &h.alice, "/v1/objects/essay.txt").await.1,
            b"second draft"
        );
        let (_, listing) = call(&h, &h.alice, "GET", list, Value::Null).await;
        assert_eq!(listing["versions"][0]["version"], 4);
        assert_eq!(
            listing["versions"][1]["version"], 3,
            "the undo can be undone"
        );

        let one = json!({ "name": "essay.txt", "version": 1 });
        assert_eq!(
            call(&h, &h.alice, "POST", "/v1/versions/purge", one)
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        let (_, me) = call(&h, &h.alice, "GET", "/v1/auth/me", Value::Null).await;
        assert!(me["old_version_bytes"].as_u64().unwrap() > 0);
        assert_eq!(
            call(&h, &h.alice, "DELETE", "/v1/versions", Value::Null)
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        let (_, me) = call(&h, &h.alice, "GET", "/v1/auth/me", Value::Null).await;
        assert_eq!(me["old_version_bytes"], 0);
        assert_eq!(
            get_bytes(&h, &h.alice, "/v1/objects/essay.txt").await.1,
            b"second draft"
        );
    }
}

#[tokio::test]
async fn a_damaged_old_version_does_not_replace_a_good_file() {
    let h = harness(None, 1_000_000, false);
    put_bytes(&h, &h.alice, "photo.raw", &[1; 9000]).await;
    put_bytes(&h, &h.alice, "photo.raw", &[2; 9000]).await;
    let hash = lg_core::Blake3::of(&[1u8; 9000]).to_hex();
    let blob = h
        ._tmp
        .path()
        .join(format!("blobs/{}/{}/{hash}", &hash[..2], &hash[2..4]));
    std::fs::write(&blob, [3u8; 9000]).unwrap();
    let wanted = json!({ "name": "photo.raw", "version": 1 });
    let (code, body) = call(&h, &h.alice, "POST", "/v1/versions/restore", wanted).await;
    assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["kind"], "data_corrupt", "{body}");
    assert_eq!(
        get_bytes(&h, &h.alice, "/v1/objects/photo.raw").await.1,
        [2u8; 9000]
    );
}

/// Overwriting a file over and over used to grow the disk without the quota or
/// the owner noticing. What is kept now fits the quota, and never costs anyone
/// an upload.
#[tokio::test]
async fn old_versions_stay_within_the_quota_and_never_refuse_an_upload() {
    let h = harness(Some(50_000), 1_000_000, false);
    let old_bytes = || async {
        let (_, me) = call(&h, &h.alice, "GET", "/v1/auth/me", Value::Null).await;
        me["old_version_bytes"].as_u64().unwrap()
    };
    for round in 0..12u8 {
        put_bytes(&h, &h.alice, "log", &vec![round; 10_000]).await;
        assert!(old_bytes().await + usage(&h) <= 50_000, "round {round}");
    }
    assert_eq!(old_bytes().await, 40_000, "as many as fit are kept");
    // A new file needs the room, through any way of uploading it.
    put_bytes(&h, &h.alice, "movie", &vec![99; 35_000]).await;
    assert_eq!(usage(&h), 45_000);
    assert!(old_bytes().await <= 5_000);
    let (_, listing) = call(&h, &h.alice, "GET", "/v1/versions?name=log", Value::Null).await;
    assert_eq!(listing["versions"].as_array().unwrap().len(), 1);
}

/// What an account has staged in open upload sessions is on the disk already.
#[tokio::test]
async fn open_upload_sessions_count_toward_the_quota_together() {
    let h = harness(Some(20_000), 1_000_000, false);
    let mut codes = Vec::new();
    let mut sessions = Vec::new();
    for name in ["a", "b", "c"] {
        let (code, body) = call(
            &h,
            &h.alice,
            "POST",
            "/v1/uploads/sessions",
            json!({ "name": name }),
        )
        .await;
        assert_eq!(code, StatusCode::CREATED, "{body}");
        let id = body["session_id"].as_str().unwrap().to_string();
        let path = format!("/v1/uploads/sessions/{id}/chunks/0");
        let chunk = Body::from(vec![name.as_bytes()[0]; 9_000]);
        let request = request(&h.alice, "PUT", &path, chunk, Some(9_000), None);
        codes.push(send(&h.app, request).await.0);
        sessions.push(id);
    }
    assert_eq!(
        codes,
        [
            StatusCode::OK,
            StatusCode::OK,
            StatusCode::PAYLOAD_TOO_LARGE
        ]
    );
    for id in &sessions[..2] {
        let path = format!("/v1/uploads/sessions/{id}/commit");
        let (code, body) = call(&h, &h.alice, "POST", &path, Value::Null).await;
        assert_eq!(code, StatusCode::CREATED, "{body}");
    }
    assert_eq!(usage(&h), 18_000);
}
