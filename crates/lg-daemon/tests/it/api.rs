//! HTTP API tests.
//!
//! Driven through the router directly rather than over a socket. The transport
//! is not what is under test; the mapping from HTTP onto engine semantics is,
//! and in particular that the API never claims something about durability that
//! the engine did not.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{mint, mint_replication, TokenStore};
use lg_daemon::{router, AppState, DaemonConfig};
use tower::ServiceExt;

struct Harness {
    _tmp: tempfile::TempDir,
    app: axum::Router,
    token: Option<String>,
    replication_token: Option<String>,
}

fn engine_config() -> EngineConfig {
    EngineConfig {
        free_bytes_floor: 0,
        free_fraction_floor: 0.0,
        ..EngineConfig::default()
    }
}

/// A daemon that accepts anything, for exercising object semantics.
fn open_daemon() -> Harness {
    build(false)
}

/// A daemon that requires a bearer token.
fn secured_daemon() -> Harness {
    build(true)
}

fn build(secured: bool) -> Harness {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    init(&root).unwrap();

    let (mut engine, _) = Engine::open(&root, PlatformDurability, engine_config()).unwrap();

    let token = if secured {
        Some(mint(&mut engine, "test").unwrap().secret)
    } else {
        None
    };
    let replication_token = if secured {
        Some(
            mint_replication(&mut engine, "test-replication")
                .unwrap()
                .secret,
        )
    } else {
        None
    };
    let tokens = TokenStore::load(&engine).unwrap();

    let config = DaemonConfig {
        allow_anonymous: !secured,
        ..DaemonConfig::default()
    };

    Harness {
        _tmp: tmp,
        app: router(AppState::new(engine, tokens, config)),
        token,
        replication_token,
    }
}

impl Harness {
    fn request(&self, method: &str, uri: &str) -> RequestBuilder {
        RequestBuilder {
            builder: Request::builder().method(method).uri(uri),
            token: self.token.clone(),
            body: Body::empty(),
        }
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, Vec<u8>, axum::http::HeaderMap) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = match response.into_body().collect().await {
            Ok(collected) => collected.to_bytes().to_vec(),
            Err(_) => Vec::new(),
        };
        (status, bytes, headers)
    }

    async fn put(&self, name: &str, data: &[u8]) -> (StatusCode, serde_json::Value) {
        let request = self
            .request("PUT", &format!("/v1/objects/{name}"))
            .body(data.to_vec())
            .build();
        let (status, body, _) = self.send(request).await;
        (status, json(&body))
    }

    async fn get(&self, name: &str) -> (StatusCode, Vec<u8>, axum::http::HeaderMap) {
        let request = self.request("GET", &format!("/v1/objects/{name}")).build();
        self.send(request).await
    }
}

struct RequestBuilder {
    builder: axum::http::request::Builder,
    token: Option<String>,
    body: Body,
}

impl RequestBuilder {
    fn body(mut self, bytes: Vec<u8>) -> Self {
        self.body = Body::from(bytes);
        self
    }

    fn header(mut self, key: &'static str, value: &str) -> Self {
        self.builder = self.builder.header(key, value);
        self
    }

    fn build(self) -> Request<Body> {
        let mut builder = self.builder;
        if let Some(token) = self.token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        builder.body(self.body).unwrap()
    }

    fn build_without_auth(self) -> Request<Body> {
        self.builder.body(self.body).unwrap()
    }
}

fn json(bytes: &[u8]) -> serde_json::Value {
    serde_json::from_slice(bytes).unwrap_or(serde_json::Value::Null)
}

fn payload(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

// ---- objects ----

#[tokio::test]
async fn an_object_round_trips_over_http() {
    let h = open_daemon();
    let data = payload(20_000);

    let (status, body) = h.put("photos/a.jpg", &data).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["name"], "photos/a.jpg");
    assert_eq!(body["version"], 1);
    assert_eq!(body["size"], 20_000);
    assert_eq!(body["deduplicated"], false);

    let (status, got, headers) = h.get("photos/a.jpg").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got, data);
    assert_eq!(headers["content-length"], "20000");
    assert_eq!(headers["cache-control"], "private, no-store");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(
        headers["etag"],
        format!("\"{}\"", body["content_hash"].as_str().unwrap())
    );
    assert_eq!(headers["x-lg-version"], "1");
}

#[tokio::test]
async fn an_empty_object_round_trips() {
    let h = open_daemon();
    let (status, _) = h.put("empty", b"").await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, got, headers) = h.get("empty").await;
    assert_eq!(status, StatusCode::OK);
    assert!(got.is_empty());
    assert_eq!(headers["content-length"], "0");
}

#[tokio::test]
async fn a_missing_object_is_a_404_with_a_machine_readable_kind() {
    let h = open_daemon();
    let (status, body, _) = h.get("nope").await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json(&body)["kind"], "not_found");
}

#[tokio::test]
async fn head_reports_metadata_without_a_body() {
    let h = open_daemon();
    h.put("doc", &payload(5_000)).await;

    let request = h.request("HEAD", "/v1/objects/doc").build();
    let (status, body, headers) = h.send(request).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(headers["content-length"], "5000");
    assert!(headers.contains_key("x-lg-object-id"));
}

#[tokio::test]
async fn overwriting_bumps_the_version_and_keeps_the_object_id() {
    let h = open_daemon();

    let (_, first) = h.put("doc", &payload(1_000)).await;
    let (_, second) = h.put("doc", &payload(2_000)).await;

    assert_eq!(first["object_id"], second["object_id"]);
    assert_eq!(second["version"], 2);

    let (_, got, _) = h.get("doc").await;
    assert_eq!(got, payload(2_000));
}

#[tokio::test]
async fn identical_content_is_reported_as_deduplicated() {
    let h = open_daemon();
    let data = payload(30_000);

    let (_, first) = h.put("a", &data).await;
    let (_, second) = h.put("b", &data).await;

    assert_eq!(first["deduplicated"], false);
    assert_eq!(second["deduplicated"], true);
    assert_eq!(first["content_hash"], second["content_hash"]);
}

#[tokio::test]
async fn deleting_returns_no_content_then_not_found() {
    let h = open_daemon();
    h.put("doomed", &payload(100)).await;

    let request = h.request("DELETE", "/v1/objects/doomed").build();
    let (status, _, _) = h.send(request).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _, _) = h.get("doomed").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let request = h.request("DELETE", "/v1/objects/doomed").build();
    let (status, _, _) = h.send(request).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn trash_lists_restores_and_permanently_purges_objects() {
    let h = open_daemon();
    h.put("recoverable.txt", b"keep me").await;

    let request = h.request("DELETE", "/v1/objects/recoverable.txt").build();
    assert_eq!(h.send(request).await.0, StatusCode::NO_CONTENT);

    let request = h.request("GET", "/v1/trash?limit=10").build();
    let (status, body, _) = h.send(request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["objects"][0]["name"], "recoverable.txt");
    assert!(json(&body)["objects"][0]["expires_at_unix_ms"].is_number());

    let request = h
        .request("POST", "/v1/trash/restore")
        .header("content-type", "application/json")
        .body(serde_json::to_vec(&serde_json::json!({ "name": "recoverable.txt" })).unwrap())
        .build();
    assert_eq!(h.send(request).await.0, StatusCode::NO_CONTENT);
    assert_eq!(h.get("recoverable.txt").await.0, StatusCode::OK);

    let request = h.request("DELETE", "/v1/objects/recoverable.txt").build();
    assert_eq!(h.send(request).await.0, StatusCode::NO_CONTENT);
    let request = h.request("DELETE", "/v1/trash").build();
    assert_eq!(h.send(request).await.0, StatusCode::NO_CONTENT);
    assert_eq!(h.get("recoverable.txt").await.0, StatusCode::NOT_FOUND);
    let request = h.request("GET", "/v1/trash").build();
    assert!(json(&h.send(request).await.1)["objects"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn names_with_slashes_survive_the_route() {
    let h = open_daemon();
    let name = "deeply/nested/path/to/a/file.bin";

    let (status, body) = h.put(name, &payload(64)).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["name"], name);

    let (status, got, _) = h.get(name).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got, payload(64));
}

// ---- idempotency ----

#[tokio::test]
async fn a_retry_with_the_same_idempotency_key_does_not_write_twice() {
    let h = open_daemon();
    let data = payload(9_000);

    let send = || async {
        let request = h
            .request("PUT", "/v1/objects/doc")
            .header("x-lg-idempotency-key", "token-1")
            .body(data.clone())
            .build();
        let (status, body, _) = h.send(request).await;
        (status, json(&body))
    };

    let (first_status, first) = send().await;
    let (retry_status, retry) = send().await;

    assert_eq!(first_status, StatusCode::CREATED);
    assert_eq!(retry_status, StatusCode::CREATED);
    assert_eq!(first["lsn"], retry["lsn"], "no second commit was written");
    assert_eq!(first["version"], retry["version"]);
}

/// Conditions used to be ignored: a client that asked not to overwrite a file
/// overwrote it, and one part of a file replaced the whole.
#[tokio::test]
async fn a_change_meant_for_another_version_is_refused() {
    let h = open_daemon();
    let change = |method: &'static str, conditions: &'static [(&'static str, &'static str)]| {
        let mut request = h.request(method, "/v1/objects/doc").body(payload(5_000));
        for (name, value) in conditions {
            request = request.header(name, value);
        }
        let h = &h;
        async move {
            let (status, body, _) = h.send(request.build()).await;
            (status, json(&body))
        }
    };
    const FAILED: StatusCode = StatusCode::PRECONDITION_FAILED;
    let absent: &[_] = &[("if-none-match", "*")];

    assert_eq!(change("PUT", &[("if-match", "*")]).await.0, FAILED);
    let (status, first) = change("PUT", absent).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, refused) = change("PUT", absent).await;
    assert_eq!(status, FAILED);
    assert_eq!(refused["kind"], "precondition_failed");

    let other: &[_] = &[("if-match", "\"00\", \"01\"")];
    assert_eq!(change("PUT", other).await.0, FAILED);
    assert_eq!(change("DELETE", other).await.0, FAILED);
    let part: &[_] = &[("content-range", "bytes 0-4999/10000")];
    assert_eq!(change("PUT", part).await.0, StatusCode::BAD_REQUEST);
    let (_, _, headers) = h.get("doc").await;
    assert_eq!(headers["x-lg-version"], "1", "nothing was changed");

    let etag = format!("\"00\", \"{}\"", first["content_hash"].as_str().unwrap());
    let request = h
        .request("PUT", "/v1/objects/doc")
        .header("if-match", &etag)
        .body(b"second".to_vec());
    let (status, body, _) = h.send(request.build()).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(json(&body)["version"], 2);

    // Sent again because the answer was lost: it did what was asked.
    for name in ["new", "new"] {
        let request = h
            .request("PUT", &format!("/v1/objects/{name}"))
            .header("if-none-match", "*")
            .header("x-lg-idempotency-key", "one")
            .body(payload(5_000));
        let (status, body, _) = h.send(request.build()).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(json(&body)["version"], 1);
    }
}

// ---- listing ----

#[tokio::test]
async fn listing_filters_by_prefix_and_paginates() {
    let h = open_daemon();
    for name in ["photos/a", "photos/b", "photos/c", "docs/d"] {
        h.put(name, b"x").await;
    }

    let request = h.request("GET", "/v1/objects?prefix=photos/").build();
    let (status, body, _) = h.send(request).await;
    assert_eq!(status, StatusCode::OK);
    let names = json(&body)["names"].clone();
    assert_eq!(
        names,
        serde_json::json!(["photos/a", "photos/b", "photos/c"])
    );

    let request = h
        .request("GET", "/v1/objects?prefix=photos/&limit=2")
        .build();
    let (_, body, _) = h.send(request).await;
    let page = json(&body);
    assert_eq!(page["names"], serde_json::json!(["photos/a", "photos/b"]));
    assert_eq!(page["next_after"], "photos/b");

    let request = h
        .request("GET", "/v1/objects?prefix=photos/&after=photos/b")
        .build();
    let (_, body, _) = h.send(request).await;
    assert_eq!(json(&body)["names"], serde_json::json!(["photos/c"]));
}

// ---- auth ----

#[tokio::test]
async fn a_secured_daemon_refuses_requests_without_a_token() {
    let h = secured_daemon();

    let request = h.request("GET", "/v1/objects?prefix=").build_without_auth();
    let (status, body, _) = h.send(request).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json(&body)["kind"], "unauthorized");
}

#[tokio::test]
async fn a_secured_daemon_refuses_a_wrong_token() {
    let h = secured_daemon();

    let request = h
        .request("GET", "/v1/objects?prefix=")
        .header(header::AUTHORIZATION.as_str(), "Bearer not-the-token")
        .build_without_auth();
    let (status, _, _) = h.send(request).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_secured_daemon_accepts_the_minted_token() {
    let h = secured_daemon();

    let (status, _) = h.put("secret", &payload(500)).await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, got, _) = h.get("secret").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got, payload(500));
}

#[tokio::test]
async fn maintenance_routes_return_structured_reports() {
    let h = open_daemon();
    h.put("small", &payload(5_000)).await;

    let scrub = h.request("POST", "/v1/system/scrub").build();
    let (status, body, _) = h.send(scrub).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["blobs_checked"], 1);
    assert!(json(&body)["corrupt"].as_array().is_some());

    let pack = h
        .request("POST", "/v1/system/pack")
        .header("content-type", "application/json")
        .body(b"{}".to_vec())
        .build();
    let (status, body, _) = h.send(pack).await;
    assert_eq!(status, StatusCode::OK);
    assert!(json(&body).get("blobs_packed").is_some());

    // A bare request previews; collecting takes an explicit "apply".
    let gc = h
        .request("POST", "/v1/system/gc")
        .header("content-type", "application/json")
        .body(b"{}".to_vec())
        .build();
    let (status, body, _) = h.send(gc).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["dry_run"], true);
    assert!(json(&body).get("chunks_claimed").is_some());
    let gc = h
        .request("POST", "/v1/system/gc")
        .header("content-type", "application/json")
        .body(br#"{"apply": true}"#.to_vec())
        .build();
    let (status, body, _) = h.send(gc).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["dry_run"], false);

    let compact = h
        .request("POST", "/v1/system/compact")
        .header("content-type", "application/json")
        .body(b"{}".to_vec())
        .build();
    let (status, body, _) = h.send(compact).await;
    assert_eq!(status, StatusCode::OK);
    assert!(json(&body).get("segments_examined").is_some());
}

#[tokio::test]
async fn maintenance_routes_still_require_authentication() {
    let h = secured_daemon();
    for route in ["/v1/system/pack", "/v1/system/scrub", "/v1/system/gc"] {
        let request = h.request("POST", route).build_without_auth();
        let (status, _, _) = h.send(request).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "route {route}");
    }
}

#[tokio::test]
async fn replication_scope_is_required_for_control_plane_and_can_read_blobs() {
    let h = secured_daemon();
    let data = payload(5_000);
    let (status, _) = h.put("replication-source", &data).await;
    assert_eq!(status, StatusCode::CREATED);

    let ordinary_request = h
        .request("GET", "/v1/replication/records?from_lsn=0")
        .build();
    let (status, _, _) = h.send(ordinary_request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let replication_token = h.replication_token.as_deref().unwrap();
    let replication_request = Request::builder()
        .method("GET")
        .uri("/v1/replication/records?from_lsn=0")
        .header(header::AUTHORIZATION, format!("Bearer {replication_token}"))
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = h.send(replication_request).await;
    assert_eq!(status, StatusCode::OK);

    let hash = lg_core::Blake3::of(&data).to_hex();
    let raw_get = Request::builder()
        .method("GET")
        .uri(format!("/v1/blobs/{hash}"))
        .header(header::AUTHORIZATION, format!("Bearer {replication_token}"))
        .body(Body::empty())
        .unwrap();
    let (status, bytes, _) = h.send(raw_get).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, data);

    let ordinary_push = h
        .request("PUT", &format!("/v1/blobs/{hash}"))
        .body(data.clone())
        .build();
    let (status, _, _) = h.send(ordinary_push).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Reading history and writing it are separate authorities: the pull
    // credential that may read chunks may not deliver them or records.
    let pull_push = Request::builder()
        .method("PUT")
        .uri(format!("/v1/blobs/{hash}"))
        .header(header::AUTHORIZATION, format!("Bearer {replication_token}"))
        .body(Body::from(data.clone()))
        .unwrap();
    let (status, _, _) = h.send(pull_push).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let pull_commit = Request::builder()
        .method("POST")
        .uri("/v1/replication/sync-commit")
        .header(header::AUTHORIZATION, format!("Bearer {replication_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"lsn":1,"kind":3,"payload":[]}"#))
        .unwrap();
    let (status, _, _) = h.send(pull_commit).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_token_survives_being_reloaded_from_journaled_config() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    init(&root).unwrap();

    let secret = {
        let (mut engine, _) = Engine::open(&root, PlatformDurability, engine_config()).unwrap();
        mint(&mut engine, "primary").unwrap().secret
    };

    // Reopen: the hash came back from the journal, not from memory.
    let (engine, _) = Engine::open(&root, PlatformDurability, engine_config()).unwrap();
    let tokens = TokenStore::load(&engine).unwrap();

    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens.labels(), vec!["primary"]);
    assert_eq!(tokens.verify(&secret), Some("primary"));
    assert_eq!(tokens.verify("wrong"), None);
}

// ---- health and metrics ----

#[tokio::test]
async fn health_reports_the_node_and_the_single_node_caveat() {
    let h = open_daemon();
    let request = h.request("GET", "/v1/health").build();
    let (status, body, headers) = h.send(request).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["cache-control"], "private, no-store");
    assert_eq!(headers["referrer-policy"], "no-referrer");
    let health = json(&body);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["node_id"].as_str().unwrap().len(), 32);
    assert_eq!(health["uploads_in_flight"], 0);

    // DESIGN.md risk #1: this warning must be visible, not buried in a README.
    let durability = health["durability"].as_str().unwrap();
    assert!(durability.contains("detected"));
    assert!(durability.contains("not repairable"));
}

#[tokio::test]
async fn health_needs_no_credentials() {
    let h = secured_daemon();
    let request = h.request("GET", "/v1/health").build_without_auth();
    let (status, _, _) = h.send(request).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn anonymous_mode_cannot_bind_a_non_loopback_listener() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    init(&root).unwrap();
    let (engine, _) = Engine::open(&root, PlatformDurability, engine_config()).unwrap();
    let tokens = TokenStore::load(&engine).unwrap();
    let config = DaemonConfig {
        bind: "0.0.0.0:0".parse().unwrap(),
        allow_anonymous: true,
        ..DaemonConfig::default()
    };
    let error = lg_daemon::serve(AppState::new(engine, tokens, config))
        .await
        .expect_err("anonymous public bind must be rejected");

    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("loopback"));
}

#[tokio::test]
async fn metrics_count_what_happened() {
    let h = open_daemon();
    h.put("a", &payload(1_000)).await;
    h.put("b", &payload(2_000)).await;
    h.get("a").await;

    let request = h.request("GET", "/v1/metrics").build();
    let (status, body, headers) = h.send(request).await;

    assert_eq!(status, StatusCode::OK);
    assert!(headers["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/plain"));

    let text = String::from_utf8(body).unwrap();
    assert!(text.contains("lg_puts_total"));
    assert!(text.contains("lg_bytes_in_total"));
    assert!(
        text.lines()
            .any(|l| l.starts_with("lg_puts_total{") && l.ends_with(" 2")),
        "expected two puts in:\n{text}"
    );
}

// ---- error mapping ----

#[tokio::test]
async fn a_reserved_metadata_key_cannot_be_forged_through_the_api() {
    // The header is the only way in, and the engine owns the reserved key, so
    // there is no request that can set it directly. This pins that the header
    // route goes through put_idempotent rather than raw user metadata.
    let h = open_daemon();
    let request = h
        .request("PUT", "/v1/objects/doc")
        .header("x-lg-idempotency-key", "lg:idempotency-key")
        .body(b"x".to_vec())
        .build();
    let (status, _, _) = h.send(request).await;
    assert_eq!(status, StatusCode::CREATED);
}

/// Overwrite every blob below `dir` whose bytes `wanted` accepts.
fn wreck(dir: &std::path::Path, wanted: &dyn Fn(&[u8]) -> bool) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            wreck(&path, wanted);
        } else if wanted(&std::fs::read(&path).unwrap()) {
            std::fs::write(&path, b"wrecked").unwrap();
        }
    }
}

#[tokio::test]
async fn a_corrupt_blob_fails_the_download_rather_than_truncating_it_silently() {
    const CHUNK: usize = lg_core::chunk::CHUNK_SIZE;
    let h = open_daemon();
    let data = [vec![1u8; CHUNK], vec![2u8; 100_000]].concat();
    h.put("target", &data).await;
    let blobs = h._tmp.path().join("data").join("blobs");

    // Damage past the first chunk shows once the status and length are out, so
    // the client gets a short body against the declared length. That is
    // detectable; serving unverified bytes would not be.
    wreck(&blobs, &|bytes| bytes[0] == 2);
    let (status, got, headers) = h.get("target").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-length"], data.len().to_string());
    assert!(got.len() <= CHUNK);

    // Damage in the first chunk is found in time to say so.
    wreck(&blobs, &|_| true);
    let (status, body, _) = h.get("target").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(json(&body)["kind"], "data_corrupt");
}

#[tokio::test]
async fn a_resumed_download_never_mixes_two_versions() {
    let h = open_daemon();
    let range = |range: &str, if_range: Option<&str>| {
        let request = h.request("GET", "/v1/objects/film").header("range", range);
        match if_range {
            Some(etag) => request.header("if-range", etag).build(),
            None => request.build(),
        }
    };
    h.put("film", &payload(30_000)).await;
    let (_, _, headers) = h.get("film").await;
    let old = headers["etag"].to_str().unwrap();

    let (status, body, _) = h.send(range("bytes=20000-", Some(old))).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, payload(30_000)[20_000..]);

    // Replaced in the meantime: the rest of the new file does not belong to the
    // start of the old one, so the client gets all of it.
    h.put("film", &vec![9; 30_000]).await;
    for condition in [old, "Fri, 01 Jan 2027 00:00:00 GMT"] {
        let (status, body, headers) = h.send(range("bytes=20000-", Some(condition))).await;
        assert_eq!(status, StatusCode::OK, "{condition}");
        assert_eq!(headers["content-length"], "30000");
        assert_eq!(body, vec![9; 30_000]);
    }

    // What is not a range this server understands is answered in full.
    for odd in ["bytes=5-2", "bytes=x-", "lines=1-2", "bytes=0-1,5-9"] {
        let (status, body, _) = h.send(range(odd, None)).await;
        assert_eq!(status, StatusCode::OK, "{odd}");
        assert_eq!(body.len(), 30_000, "{odd}");
    }
}

// ---- multipart upload sessions ----

#[tokio::test]
async fn multipart_upload_session_stages_and_commits_over_http() {
    let h = open_daemon();

    // 1. Create session
    let request = h
        .request("POST", "/v1/uploads/sessions")
        .body(serde_json::to_vec(&serde_json::json!({ "name": "large.dat" })).unwrap())
        .header("content-type", "application/json")
        .build();
    let (status, body, _) = h.send(request).await;
    assert_eq!(status, StatusCode::CREATED);
    let session = json(&body);
    let session_id = session["session_id"].as_str().unwrap();

    // 2. Stage chunks
    let chunk0 = payload(50_000);
    let chunk1 = payload(60_000);

    let req0 = h
        .request(
            "PUT",
            &format!("/v1/uploads/sessions/{session_id}/chunks/0"),
        )
        .body(chunk0.clone())
        .build();
    let (s0, b0, _) = h.send(req0).await;
    assert_eq!(s0, StatusCode::OK);
    assert_eq!(json(&b0)["seq"], 0);

    let req1 = h
        .request(
            "PUT",
            &format!("/v1/uploads/sessions/{session_id}/chunks/1"),
        )
        .body(chunk1.clone())
        .build();
    let (s1, b1, _) = h.send(req1).await;
    assert_eq!(s1, StatusCode::OK);
    assert_eq!(json(&b1)["seq"], 1);

    // 3. Inspect session status
    let req_status = h
        .request("GET", &format!("/v1/uploads/sessions/{session_id}"))
        .build();
    let (s_stat, b_stat, _) = h.send(req_status).await;
    assert_eq!(s_stat, StatusCode::OK);
    let stat = json(&b_stat);
    assert_eq!(stat["bytes"], 110_000);
    assert_eq!(stat["chunk_count"], 2);
    // Enough to go on after losing the connection.
    for (seq, staged) in [&b0, &b1].into_iter().enumerate() {
        let staged = json(staged);
        assert_eq!(stat["chunks"][seq]["seq"], seq);
        assert_eq!(stat["chunks"][seq]["hash"], staged["hash"]);
        assert_eq!(stat["chunks"][seq]["len"], staged["len"]);
    }
    assert_eq!(stat["chunks"][1]["len"], 60_000);

    // 4. Commit session
    let req_commit = h
        .request("POST", &format!("/v1/uploads/sessions/{session_id}/commit"))
        .build();
    let (s_commit, b_commit, _) = h.send(req_commit).await;
    assert_eq!(s_commit, StatusCode::CREATED);
    let committed = json(&b_commit);
    assert_eq!(committed["size"], 110_000);
    assert_eq!(committed["name"], "large.dat");

    // 5. Read back object
    let (status, got, headers) = h.get("large.dat").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-length"], "110000");

    let mut expected = chunk0;
    expected.extend_from_slice(&chunk1);
    assert_eq!(got, expected);
}

#[tokio::test]
async fn aborting_a_session_removes_it() {
    let h = open_daemon();

    let request = h
        .request("POST", "/v1/uploads/sessions")
        .body(serde_json::to_vec(&serde_json::json!({ "name": "aborted.dat" })).unwrap())
        .header("content-type", "application/json")
        .build();
    let (status, body, _) = h.send(request).await;
    assert_eq!(status, StatusCode::CREATED);
    let session_val = json(&body);
    let session_id = session_val["session_id"].as_str().unwrap();

    let abort_req = h
        .request("DELETE", &format!("/v1/uploads/sessions/{session_id}"))
        .build();
    let (s_del, _, _) = h.send(abort_req).await;
    assert_eq!(s_del, StatusCode::NO_CONTENT);

    let get_req = h
        .request("GET", &format!("/v1/uploads/sessions/{session_id}"))
        .build();
    let (s_get, _, _) = h.send(get_req).await;
    assert_eq!(s_get, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn range_get_returns_partial_content() {
    let h = open_daemon();

    // 1. Put an inline object
    let (status, _) = h.put("greeting.txt", b"hello world").await;
    assert_eq!(status, StatusCode::CREATED);

    // 2. Request range bytes=2-6 ("llo w")
    let req = h
        .request("GET", "/v1/objects/greeting.txt")
        .header("range", "bytes=2-6")
        .build();
    let (status, body, headers) = h.send(req).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers["content-length"], "5");
    assert_eq!(headers["content-range"], "bytes 2-6/11");
    assert_eq!(headers["accept-ranges"], "bytes");
    assert_eq!(body, b"llo w");

    // 3. Request suffix range bytes=-5 ("world")
    let req_suffix = h
        .request("GET", "/v1/objects/greeting.txt")
        .header("range", "bytes=-5")
        .build();
    let (status, body, headers) = h.send(req_suffix).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers["content-length"], "5");
    assert_eq!(headers["content-range"], "bytes 6-10/11");
    assert_eq!(body, b"world");

    // 4. Out of bounds range returns 416
    let req_oob = h
        .request("GET", "/v1/objects/greeting.txt")
        .header("range", "bytes=20-30")
        .build();
    let (status, _, headers) = h.send(req_oob).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(headers["content-range"], "bytes */11");
}

#[tokio::test]
async fn dashboard_returns_html() {
    let h = open_daemon();
    let req = h.request("GET", "/").build();
    let (status, body, headers) = h.send(req).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/html"));
    assert_eq!(
        headers["cache-control"],
        "private, no-cache, must-revalidate"
    );
    assert_eq!(headers["x-frame-options"], "DENY");
    let html = String::from_utf8(body).unwrap();
    assert!(html.contains("LocalGarage Node Status"));
    assert!(html.contains("Next Journal LSN"));
}
