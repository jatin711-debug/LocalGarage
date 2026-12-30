use std::net::SocketAddr;
use std::time::Duration;

use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::TokenStore;
use lg_daemon::replication::FollowConfig;
use lg_daemon::{router, AppState, DaemonConfig};
use tokio::net::TcpListener;

async fn spawn_test_server(
    data_dir: &std::path::Path,
    follow: Option<FollowConfig>,
) -> (SocketAddr, tokio::sync::broadcast::Sender<()>, AppState) {
    spawn_node(data_dir, follow, false).await
}

/// A passive node that accepts history pushed by a synchronous primary.
async fn spawn_sync_receiver(
    data_dir: &std::path::Path,
) -> (SocketAddr, tokio::sync::broadcast::Sender<()>, AppState) {
    spawn_node(data_dir, None, true).await
}

async fn spawn_node(
    data_dir: &std::path::Path,
    follow: Option<FollowConfig>,
    accept_sync_replication: bool,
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

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::broadcast::channel::<()>(1);
    let shutdown_rep = shutdown_tx.subscribe();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let config = DaemonConfig {
        bind: addr,
        allow_anonymous: true,
        scrub_interval: None,
        gc_interval: None,
        session_sweep_interval: None,
        tls: None,
        follow: follow.clone(),
        accept_sync_replication,
        ..DaemonConfig::default()
    };

    let tokens = TokenStore::load(&engine).unwrap();
    let app_state = AppState::new(engine, tokens, config);
    let app = router(app_state.clone());

    let state_for_rep = app_state.clone();
    if let Some(f_cfg) = follow {
        tokio::spawn(async move {
            lg_daemon::replication::run_replication_loop(state_for_rep, f_cfg, shutdown_rep).await;
        });
    }

    tokio::spawn(async move {
        loop {
            tokio::select! {
                res = listener.accept() => {
                    let (stream, _) = match res {
                        Ok(s) => s,
                        Err(_) => break,
                    };
                    let tower_service = app.clone();
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let hyper_service = hyper_util::service::TowerToHyperService::new(tower_service);
                        let _ = Builder::new(TokioExecutor::new())
                            .serve_connection(io, hyper_service)
                            .await;
                    });
                }
                _ = shutdown_rx.recv() => break,
            }
        }
    });

    (addr, shutdown_tx, app_state)
}

#[tokio::test]
async fn replication_stream_and_chunk_pull_between_daemons() {
    let tmp_primary = tempfile::tempdir().unwrap();
    let tmp_follower = tempfile::tempdir().unwrap();

    let (primary_addr, _shutdown_p, state_p) = spawn_test_server(tmp_primary.path(), None).await;
    let primary_url = format!("http://{primary_addr}");

    let follow_cfg = FollowConfig {
        primary_url: primary_url.clone(),
        token: None,
        insecure: true,
        ca_cert: None,
    };

    let (follower_addr, _shutdown_f, state_f) =
        spawn_test_server(tmp_follower.path(), Some(follow_cfg)).await;
    let follower_url = format!("http://{follower_addr}");

    let client = reqwest::Client::new();

    // 1. Verify follower health reports follower role
    let health_resp: serde_json::Value = client
        .get(format!("{follower_url}/v1/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health_resp["role"], "follower");
    assert_eq!(health_resp["primary_url"], primary_url);

    // 2. Put inline object on Primary
    let res = client
        .put(format!("{primary_url}/v1/objects/inline.txt"))
        .body("small inline content")
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success());

    // 3. Put multi-chunk object on Primary (100 KB)
    let big_data = vec![77u8; 100_000];
    let res = client
        .put(format!("{primary_url}/v1/objects/large.bin"))
        .body(big_data.clone())
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success());

    // 4. Delete inline object on Primary
    let res = client
        .delete(format!("{primary_url}/v1/objects/inline.txt"))
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success());

    // 5. Wait for follower replication loop to process records
    caught_up(&state_p, &state_f).await;

    // 6. Assert follower reflects deleted object as 404
    let res = client
        .get(format!("{follower_url}/v1/objects/inline.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::NOT_FOUND);

    // 7. Assert follower downloaded and verified the large chunked object
    let res = client
        .get(format!("{follower_url}/v1/objects/large.bin"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    let downloaded_bytes = res.bytes().await.unwrap();
    assert_eq!(downloaded_bytes.len(), 100_000);
    assert_eq!(downloaded_bytes.as_ref(), big_data.as_slice());

    // 8. Assert follower list matches primary
    let list_resp: serde_json::Value = client
        .get(format!("{follower_url}/v1/objects"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list_resp["names"], serde_json::json!(["large.bin"]));
}

#[tokio::test]
async fn peer_self_healing_from_primary() {
    let tmp_primary = tempfile::tempdir().unwrap();
    let tmp_follower = tempfile::tempdir().unwrap();

    let (primary_addr, _shutdown_p, state_p) = spawn_test_server(tmp_primary.path(), None).await;
    let primary_url = format!("http://{primary_addr}");

    let follow_cfg = FollowConfig {
        primary_url: primary_url.clone(),
        token: None,
        insecure: true,
        ca_cert: None,
    };

    let (follower_addr, _shutdown_f, state_f) =
        spawn_test_server(tmp_follower.path(), Some(follow_cfg.clone())).await;
    let follower_url = format!("http://{follower_addr}");

    let client = reqwest::Client::new();

    // 1. Upload a large object to primary
    let payload = vec![88u8; 150_000];
    let res = client
        .put(format!("{primary_url}/v1/objects/heal_me.bin"))
        .body(payload.clone())
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success());

    // 2. Wait for follower to replicate
    caught_up(&state_p, &state_f).await;

    // 3. Confirm follower has it
    let res = client
        .get(format!("{follower_url}/v1/objects/heal_me.bin"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);

    // 4. Intentionally corrupt all chunk files in follower's blobs/ directory
    let blobs_dir = tmp_follower.path().join("blobs");
    let mut corrupted_count = 0;
    for entry in walkdir(blobs_dir.as_path()) {
        if entry.is_file() {
            std::fs::write(&entry, b"corrupted bytes on disk!").unwrap();
            corrupted_count += 1;
        }
    }
    assert!(corrupted_count > 0);

    // 5. Run a scrub pass on follower and trigger self-healing
    let engine = state_f.engine();
    let report = tokio::task::spawn_blocking(move || {
        let guard = engine.lock();
        guard.scrub().unwrap()
    })
    .await
    .unwrap();

    assert!(!report.corrupt.is_empty());

    // Run self-healing: follower pulls intact chunks from primary
    let c = lg_daemon::replication::create_replication_client(&follow_cfg).unwrap();
    for corrupt_hash in &report.corrupt {
        let blob_url = format!("{primary_url}/v1/blobs/{}", corrupt_hash.to_hex());
        let resp = c.get(&blob_url).send().await.unwrap();
        assert!(resp.status().is_success());
        let good_bytes = resp.bytes().await.unwrap();

        let eng = state_f.engine();
        let hash = *corrupt_hash;
        tokio::task::spawn_blocking(move || {
            let mut g = eng.lock();
            g.repair_blob(&hash, &good_bytes).unwrap();
        })
        .await
        .unwrap();
    }

    // 6. Assert subsequent scrub is completely clean
    let engine = state_f.engine();
    let clean_report = tokio::task::spawn_blocking(move || {
        let guard = engine.lock();
        guard.scrub().unwrap()
    })
    .await
    .unwrap();
    assert!(clean_report.is_clean());

    // 7. Reading the object from follower succeeds and matches original byte-for-byte!
    let res = client
        .get(format!("{follower_url}/v1/objects/heal_me.bin"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    let downloaded = res.bytes().await.unwrap();
    assert_eq!(downloaded.as_ref(), payload.as_slice());
}

fn walkdir(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                files.extend(walkdir(&p));
            } else {
                files.push(p);
            }
        }
    }
    files
}

#[tokio::test]
async fn follower_strictly_rejects_mutating_writes_with_403_read_only_replica() {
    let tmp_primary = tempfile::tempdir().unwrap();
    let tmp_follower = tempfile::tempdir().unwrap();

    let (primary_addr, _shutdown_p, _state_p) = spawn_test_server(tmp_primary.path(), None).await;
    let primary_url = format!("http://{primary_addr}");

    let follow_cfg = FollowConfig {
        primary_url: primary_url.clone(),
        token: None,
        insecure: true,
        ca_cert: None,
    };

    let (follower_addr, _shutdown_f, _state_f) =
        spawn_test_server(tmp_follower.path(), Some(follow_cfg)).await;
    let follower_url = format!("http://{follower_addr}");
    let client = reqwest::Client::new();

    // 1. PUT on follower is rejected with 403 Forbidden
    let res = client
        .put(format!("{follower_url}/v1/objects/illegal_write.txt"))
        .body("should fail")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::FORBIDDEN);
    let body: serde_json::Value = res.json().await.unwrap();
    assert_eq!(body["kind"], "read_only_replica");

    // 2. DELETE on follower is rejected with 403 Forbidden
    let res = client
        .delete(format!("{follower_url}/v1/objects/some_obj.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::FORBIDDEN);
    let body: serde_json::Value = res.json().await.unwrap();
    assert_eq!(body["kind"], "read_only_replica");

    // 3. Create upload session on follower is rejected with 403 Forbidden
    let res = client
        .post(format!("{follower_url}/v1/uploads/sessions"))
        .json(&serde_json::json!({ "name": "forbidden_session" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::FORBIDDEN);
    let body: serde_json::Value = res.json().await.unwrap();
    assert_eq!(body["kind"], "read_only_replica");
}

#[tokio::test]
async fn replication_preserves_exact_lsn_and_rejects_gaps() {
    let tmp_primary = tempfile::tempdir().unwrap();
    let tmp_follower = tempfile::tempdir().unwrap();

    let (primary_addr, _shutdown_p, state_p) = spawn_test_server(tmp_primary.path(), None).await;
    let primary_url = format!("http://{primary_addr}");

    let follow_cfg = FollowConfig {
        primary_url: primary_url.clone(),
        token: None,
        insecure: true,
        ca_cert: None,
    };

    let (_follower_addr, _shutdown_f, state_f) =
        spawn_test_server(tmp_follower.path(), Some(follow_cfg)).await;
    let client = reqwest::Client::new();

    // 1. Write 3 objects on primary
    for i in 1..=3 {
        let res = client
            .put(format!("{primary_url}/v1/objects/obj{i}.txt"))
            .body(format!("content {i}"))
            .send()
            .await
            .unwrap();
        assert!(res.status().is_success());
    }

    // 2. Wait for follower to catch up
    caught_up(&state_p, &state_f).await;

    // 3. Assert follower next_lsn matches primary next_lsn exactly
    let p_lsn = state_p.engine().lock().next_lsn();
    let f_lsn = state_f.engine().lock().next_lsn();
    assert_eq!(p_lsn, f_lsn);
    assert_eq!(p_lsn, 3); // 3 commits (LSN 0, 1, 2) -> next_lsn is 3

    // 4. Assert engine refuses to apply an out-of-order LSN gap (e.g. expected 3, supplied 10)
    let dummy_record = lg_core::journal::Record::ConfigSet(lg_core::journal::ConfigSet {
        key: "test".to_string(),
        value: "val".to_string(),
        set_at_unix_ms: 1000,
    });
    let gap_res = state_f
        .engine()
        .lock()
        .apply_replicated_record(10, &dummy_record);
    assert!(gap_res.is_err());
    assert!(matches!(
        gap_res.unwrap_err(),
        lg_core::Error::LsnGap {
            expected: 3,
            got: 10
        }
    ));
}

async fn spawn_sync_primary_server(
    data_dir: &std::path::Path,
    sync_follower: FollowConfig,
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

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::broadcast::channel::<()>(1);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let config = DaemonConfig {
        bind: addr,
        allow_anonymous: true,
        scrub_interval: None,
        gc_interval: None,
        session_sweep_interval: None,
        tls: None,
        follow: None,
        sync_follower: Some(sync_follower),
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
                    tokio::spawn(async move {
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
async fn synchronous_2node_replication_zero_rpo_guarantee() {
    let tmp_primary = tempfile::tempdir().unwrap();
    let tmp_follower = tempfile::tempdir().unwrap();

    // 1. Spawn follower (pure passive follower node without active pull loop)
    let (follower_addr, _shutdown_f, state_f) = spawn_sync_receiver(tmp_follower.path()).await;
    let follower_url = format!("http://{follower_addr}");

    // 2. Spawn primary configured with synchronous replication to follower
    let sync_cfg = FollowConfig {
        primary_url: follower_url.clone(),
        token: None,
        insecure: true,
        ca_cert: None,
    };
    let (primary_addr, _shutdown_p, state_p) =
        spawn_sync_primary_server(tmp_primary.path(), sync_cfg).await;
    let primary_url = format!("http://{primary_addr}");

    let client = reqwest::Client::new();

    // 3. Put an inline object and a chunked object on primary
    let res1 = client
        .put(format!("{primary_url}/v1/objects/inline.txt"))
        .body("hello synchronous zero rpo replication!")
        .send()
        .await
        .unwrap();
    assert_eq!(res1.status(), reqwest::StatusCode::CREATED);

    let large_data = vec![42u8; 150_000]; // 150 KB chunked
    let res2 = client
        .put(format!("{primary_url}/v1/objects/large.bin"))
        .body(large_data.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(res2.status(), reqwest::StatusCode::CREATED);

    // 4. By the time primary returns HTTP 201 Created, follower MUST already have the exact data and LSN
    // Zero RPO: no sleep needed!
    let p_lsn = state_p.engine().lock().next_lsn();
    let f_lsn = state_f.engine().lock().next_lsn();
    assert_eq!(p_lsn, f_lsn);
    assert_eq!(p_lsn, 2);

    // Read directly from follower
    let f_res1 = client
        .get(format!("{follower_url}/v1/objects/inline.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(f_res1.status(), reqwest::StatusCode::OK);
    assert_eq!(
        f_res1.text().await.unwrap(),
        "hello synchronous zero rpo replication!"
    );

    let f_res2 = client
        .get(format!("{follower_url}/v1/objects/large.bin"))
        .send()
        .await
        .unwrap();
    assert_eq!(f_res2.status(), reqwest::StatusCode::OK);
    assert_eq!(f_res2.bytes().await.unwrap().as_ref(), &large_data[..]);
}

async fn spawn_sync_pair() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    String,
    String,
    AppState,
    AppState,
    [tokio::sync::broadcast::Sender<()>; 2],
) {
    let tmp_primary = tempfile::tempdir().unwrap();
    let tmp_follower = tempfile::tempdir().unwrap();
    let (follower_addr, shutdown_f, state_f) = spawn_sync_receiver(tmp_follower.path()).await;
    let follower_url = format!("http://{follower_addr}");
    let sync_cfg = FollowConfig {
        primary_url: follower_url.clone(),
        token: None,
        insecure: true,
        ca_cert: None,
    };
    let (primary_addr, shutdown_p, state_p) =
        spawn_sync_primary_server(tmp_primary.path(), sync_cfg).await;
    (
        tmp_primary,
        tmp_follower,
        format!("http://{primary_addr}"),
        follower_url,
        state_p,
        state_f,
        [shutdown_p, shutdown_f],
    )
}

/// Full-size chunks exceed axum's 2 MiB extractor default, so before the
/// route limits were raised every multi-megabyte upload committed locally and
/// then failed replication with a follower 413.
#[tokio::test]
async fn synchronous_replication_carries_full_size_chunks() {
    let (_p, _f, primary_url, follower_url, state_p, state_f, _shutdown) = spawn_sync_pair().await;
    let client = reqwest::Client::new();

    // Two full 4 MiB chunks and a partial one.
    let data: Vec<u8> = (0..(9 * 1024 * 1024u32))
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let res = client
        .put(format!("{primary_url}/v1/objects/big.bin"))
        .body(data.clone())
        .send()
        .await
        .unwrap();
    let status = res.status();
    assert_eq!(
        status,
        reqwest::StatusCode::CREATED,
        "{}",
        res.text().await.unwrap_or_default()
    );
    assert_eq!(
        state_p.engine().lock().next_lsn(),
        state_f.engine().lock().next_lsn()
    );

    let got = client
        .get(format!("{follower_url}/v1/objects/big.bin"))
        .send()
        .await
        .unwrap();
    assert_eq!(got.status(), reqwest::StatusCode::OK);
    assert!(got.bytes().await.unwrap().as_ref() == &data[..]);
}

/// A follower whose journal has reached the same positions with different
/// records must never acknowledge a write it does not hold.
#[tokio::test]
async fn synchronous_replication_refuses_a_follower_with_different_history() {
    let (_p, _f, primary_url, follower_url, _state_p, state_f, _shutdown) = spawn_sync_pair().await;
    let client = reqwest::Client::new();

    // The follower's own history occupies LSN 0.
    state_f
        .engine()
        .lock()
        .put("follower-only.txt", &b"written on the follower"[..])
        .unwrap();

    // Primary LSN 0: the follower is already past it, with a different record.
    let res = client
        .put(format!("{primary_url}/v1/objects/first.txt"))
        .body("first primary write")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let body: serde_json::Value = res.json().await.unwrap();
    assert_eq!(body["kind"], "sync_replication_history_diverged", "{body}");

    // Primary LSN 1: the follower's next position, but its LSN 0 is not ours.
    // Appending here would splice two histories together.
    let res = client
        .put(format!("{primary_url}/v1/objects/second.txt"))
        .body("second primary write")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let body: serde_json::Value = res.json().await.unwrap();
    assert_eq!(body["kind"], "sync_replication_history_diverged", "{body}");

    assert_eq!(
        state_f.engine().lock().next_lsn(),
        1,
        "follower was appended to"
    );
    for name in ["first.txt", "second.txt"] {
        let res = client
            .get(format!("{follower_url}/v1/objects/{name}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::NOT_FOUND, "{name}");
    }
}

/// Wait until the follower has applied everything the primary has committed.
async fn caught_up(primary: &AppState, follower: &AppState) {
    let next_lsn = |state: &AppState| state.engine().lock().next_lsn();
    eventually(|| next_lsn(follower) == next_lsn(primary)).await;
}

/// Wait until `check` holds, for at most a few seconds.
async fn eventually(mut check: impl FnMut() -> bool) {
    for _ in 0..100 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("condition not reached in time");
}

/// Pushed history is accepted only by a node configured to receive it. A
/// primary that accepted it would let a replication credential splice records
/// into its journal.
#[tokio::test]
async fn a_primary_refuses_pushed_history() {
    let tmp = tempfile::tempdir().unwrap();
    let (addr, _shutdown, state) = spawn_test_server(tmp.path(), None).await;
    let client = reqwest::Client::new();

    let record = lg_core::journal::Record::ConfigSet(lg_core::journal::ConfigSet {
        key: "injected".to_string(),
        value: "by a peer".to_string(),
        set_at_unix_ms: 1,
    });
    let res = client
        .post(format!("http://{addr}/v1/replication/sync-commit"))
        .json(&serde_json::json!({
            "lsn": 0,
            "kind": record.kind(),
            "payload": record.encode().unwrap(),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::FORBIDDEN);
    let body: serde_json::Value = res.json().await.unwrap();
    assert_eq!(body["kind"], "replication_receive_disabled", "{body}");
    assert_eq!(state.engine().lock().next_lsn(), 0, "nothing was appended");
}

/// Promotion is what a follower is for: it must be accepted while following,
/// stop replication before the node takes its own writes, and survive a
/// restart with the same follow flags.
#[tokio::test]
async fn a_running_follower_can_be_promoted_over_http() {
    let tmp_primary = tempfile::tempdir().unwrap();
    let tmp_follower = tempfile::tempdir().unwrap();
    let (primary_addr, _shutdown_p, state_p) = spawn_test_server(tmp_primary.path(), None).await;
    let primary_url = format!("http://{primary_addr}");
    let follow_cfg = FollowConfig {
        primary_url: primary_url.clone(),
        token: None,
        insecure: true,
        ca_cert: None,
    };
    let (follower_addr, _shutdown_f, state_f) =
        spawn_test_server(tmp_follower.path(), Some(follow_cfg.clone())).await;
    let follower_url = format!("http://{follower_addr}");
    let client = reqwest::Client::new();

    let res = client
        .put(format!("{primary_url}/v1/objects/before.txt"))
        .body("replicated before promotion")
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success());
    let primary_next = state_p.engine().lock().next_lsn();
    eventually(|| state_f.engine().lock().next_lsn() == primary_next).await;

    // The primary tracks how far its follower got; the follower reports how
    // far behind it is.
    eventually(|| state_p.replication().slowest_follower_lsn() == Some(primary_next)).await;
    let status = state_f.replication().follower_status();
    assert_eq!(
        status.state,
        lg_daemon::replication::FollowerState::Streaming
    );
    assert_eq!(status.source_next_lsn, Some(primary_next));

    let res = client
        .post(format!("{follower_url}/v1/system/promote"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        reqwest::StatusCode::OK,
        "{:?}",
        res.text().await
    );
    let health: serde_json::Value = client
        .get(format!("{follower_url}/v1/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["role"], "primary");

    // The promoted node takes writes, and the old primary's later history no
    // longer reaches it.
    let res = client
        .put(format!("{follower_url}/v1/objects/after.txt"))
        .body("written on the promoted node")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::CREATED);
    let res = client
        .put(format!("{primary_url}/v1/objects/stale.txt"))
        .body("written on the old primary")
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success());
    tokio::time::sleep(Duration::from_millis(600)).await;
    let res = client
        .get(format!("{follower_url}/v1/objects/stale.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::NOT_FOUND);
    let res = client
        .get(format!("{follower_url}/v1/objects/before.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);

    // The durable promotion outlives the follow flags it was started with.
    let promoted_node = state_f.node_id().to_string();
    assert_eq!(
        state_f
            .engine()
            .lock()
            .config(lg_daemon::replication::PROMOTED_NODE_KEY)
            .unwrap()
            .as_deref(),
        Some(promoted_node.as_str())
    );
}

#[tokio::test]
async fn a_recorded_promotion_keeps_a_restarted_node_primary() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    let (mut engine, _) =
        Engine::open(tmp.path(), PlatformDurability, EngineConfig::default()).unwrap();
    let node = engine.node_id().to_string();
    engine
        .set_config(lg_daemon::replication::PROMOTED_NODE_KEY, &node)
        .unwrap();
    let tokens = TokenStore::load(&engine).unwrap();
    let state = AppState::new(
        engine,
        tokens,
        DaemonConfig {
            follow: Some(FollowConfig {
                primary_url: "http://127.0.0.1:9".to_string(),
                token: None,
                insecure: true,
                ca_cert: None,
            }),
            ..DaemonConfig::default()
        },
    );
    assert!(!state.is_replica());
    assert_eq!(state.role(), "primary");
}

/// A promotion replicated from another node names that node, not this one,
/// and must not stop this follower from following.
#[tokio::test]
async fn a_replicated_promotion_of_another_node_is_not_ours() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    let (mut engine, _) =
        Engine::open(tmp.path(), PlatformDurability, EngineConfig::default()).unwrap();
    engine
        .set_config(
            lg_daemon::replication::PROMOTED_NODE_KEY,
            "00000000000000000000000000000001",
        )
        .unwrap();
    let tokens = TokenStore::load(&engine).unwrap();
    let state = AppState::new(
        engine,
        tokens,
        DaemonConfig {
            follow: Some(FollowConfig {
                primary_url: "http://127.0.0.1:9".to_string(),
                token: None,
                insecure: true,
                ca_cert: None,
            }),
            ..DaemonConfig::default()
        },
    );
    assert!(state.is_replica());
}
