//! Buffered puts carry an idempotency key and re-send it after a failure the
//! daemon reports as retryable, so a write that reached the journal is
//! applied once and its result reaches the caller.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::put;
use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{mint, TokenStore};
use lg_daemon::{router, AppState, DaemonConfig};
use lg_sdk::{Client, Error, WRITE_RETRIES};
use serde_json::json;

/// A stand-in daemon that answers each PUT from a script and records the
/// idempotency key each one carried.
#[derive(Clone, Default)]
struct Script {
    replies: Arc<Mutex<Vec<(StatusCode, serde_json::Value)>>>,
    keys: Arc<Mutex<Vec<Option<String>>>>,
}

async fn scripted(replies: Vec<(StatusCode, serde_json::Value)>) -> (Client, Script) {
    let script = Script {
        replies: Arc::new(Mutex::new(replies)),
        ..Script::default()
    };
    let state = script.clone();
    let app = axum::Router::new().route(
        "/v1/objects/{*name}",
        put(move |headers: HeaderMap| {
            let state = state.clone();
            async move {
                state.keys.lock().unwrap().push(
                    headers
                        .get("x-lg-idempotency-key")
                        .map(|v| v.to_str().unwrap().to_string()),
                );
                let (status, body) = state.replies.lock().unwrap().remove(0);
                let mut response: Response = (status, axum::Json(body)).into_response();
                if status == StatusCode::SERVICE_UNAVAILABLE {
                    response
                        .headers_mut()
                        .insert("retry-after", "1".parse().unwrap());
                }
                response
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (Client::new(format!("http://{addr}")).unwrap(), script)
}

fn behind() -> (StatusCode, serde_json::Value) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({
            "kind": "index_behind",
            "error": "committed at lsn 7, but the index could not be updated",
            "committed": true,
            "durable_through_lsn": 7,
        }),
    )
}

fn created() -> (StatusCode, serde_json::Value) {
    (
        StatusCode::CREATED,
        json!({
            "name": "a.txt", "object_id": "o1", "version": 1, "size": 1,
            "content_hash": "00", "lsn": 7, "deduplicated": true,
        }),
    )
}

#[tokio::test]
async fn a_committed_write_is_resent_with_the_same_key_until_it_lands() {
    let stale = (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({ "kind": "index_stale", "error": "catching up" }),
    );
    let (client, script) = scripted(vec![behind(), stale, created()]).await;
    let meta = client.put("a.txt", &b"a"[..]).await.unwrap();
    assert!(meta.deduplicated);

    let keys = script.keys.lock().unwrap().clone();
    assert_eq!(keys.len(), 3);
    let first = keys[0].clone().expect("a generated key");
    assert_eq!(first.len(), 32);
    assert!(keys
        .iter()
        .all(|key| key.as_deref() == Some(first.as_str())));
}

#[tokio::test]
async fn retries_are_bounded_and_the_error_says_the_write_is_durable() {
    let replies = (0..=WRITE_RETRIES).map(|_| behind()).collect();
    let (client, script) = scripted(replies).await;
    let error = client
        .put_with_idempotency("a.txt", &b"a"[..], Some("mine"))
        .await
        .unwrap_err();
    assert!(error.is_committed(), "{error}");
    assert_eq!(error.kind(), Some("index_behind"));
    let keys = script.keys.lock().unwrap().clone();
    assert_eq!(keys.len(), WRITE_RETRIES as usize + 1);
    assert!(keys.iter().all(|key| key.as_deref() == Some("mine")));
}

#[tokio::test]
async fn other_failures_keep_the_daemons_kind_and_are_not_retried() {
    let too_large = (
        StatusCode::PAYLOAD_TOO_LARGE,
        json!({ "kind": "too_large", "error": "over quota" }),
    );
    let (client, script) = scripted(vec![too_large]).await;
    match client.put("a.txt", &b"a"[..]).await.unwrap_err() {
        Error::Api { kind, message, .. } => {
            assert_eq!(kind, "too_large");
            assert_eq!(message, "over quota");
        }
        other => panic!("unexpected error {other:?}"),
    }
    assert_eq!(script.keys.lock().unwrap().len(), 1);
}

/// The contract the retries rely on, against the real daemon: a write re-sent
/// with the same key returns the first result instead of a second version.
#[tokio::test]
async fn the_daemon_applies_a_key_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    init(&root).unwrap();
    let config = EngineConfig {
        free_bytes_floor: 0,
        free_fraction_floor: 0.0,
        ..EngineConfig::default()
    };
    let (mut engine, _) = Engine::open(&root, PlatformDurability, config).unwrap();
    let token = mint(&mut engine, "primary").unwrap().secret;
    let tokens = TokenStore::load(&engine).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let state = AppState::new(
        engine,
        tokens,
        DaemonConfig {
            bind: addr,
            scrub_interval: None,
            gc_interval: None,
            session_sweep_interval: None,
            ..DaemonConfig::default()
        },
    );
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = Client::with_token(format!("http://{addr}"), token).unwrap();
    let first = client
        .put_with_idempotency("k.txt", &b"once"[..], Some("key-1"))
        .await
        .unwrap();
    let again = client
        .put_with_idempotency("k.txt", &b"once"[..], Some("key-1"))
        .await
        .unwrap();
    assert!(!first.deduplicated);
    assert!(again.deduplicated);
    assert_eq!(again.version, first.version);
    assert_eq!(again.lsn, first.lsn);

    // Without a key from the caller, each put is its own write.
    let a = client.put("k.txt", &b"twice"[..]).await.unwrap();
    let b = client.put("k.txt", &b"twice"[..]).await.unwrap();
    assert_eq!(b.version, a.version + 1);
}
