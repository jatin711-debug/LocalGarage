//! `docs/API.md` is a promise. These tests keep the daemon and the document
//! together: within 1.x, a line here may be added but not changed.

use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{create_account, mint_user_token, TokenStore};
use lg_daemon::{router, AppState, DaemonConfig};
use serde_json::{json, Value};
use tower::ServiceExt;

const DOCUMENT: &str = include_str!("../../../../docs/API.md");

#[test]
fn every_route_is_documented() {
    let source = include_str!("../../src/lib.rs");
    let routes: Vec<_> = source
        .split('"')
        .filter(|text| text.starts_with("/v1/") || text.starts_with("/drop/"))
        .filter(|text| !text.ends_with('/') && !text.contains(' '))
        .map(|text| {
            text.replace("{*name}", "{name}")
                .replace("{session_id}", "{id}")
                .replace("{token_id}", "{id}")
        })
        .collect();
    assert!(routes.len() > 50, "the routes moved: {routes:?}");
    for route in routes {
        // Followed by something that cannot go on with the path.
        let found = DOCUMENT.match_indices(&route).any(|(at, _)| {
            let next = DOCUMENT[at + route.len()..].chars().next();
            matches!(next, Some('`' | '?' | ' ' | '\n'))
        });
        assert!(found, "docs/API.md does not mention {route}");
    }
}

#[tokio::test]
async fn answers_have_the_documented_fields() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    let config = EngineConfig {
        free_bytes_floor: 0,
        free_fraction_floor: 0.0,
        ..EngineConfig::default()
    };
    let (mut engine, _) = Engine::open(tmp.path(), PlatformDurability, config).unwrap();
    let account = create_account(&mut engine, "ana", "a-long-password", "admin", None).unwrap();
    let scopes = vec!["objects:read".to_string(), "objects:write".to_string()];
    let token = mint_user_token(&mut engine, &account, "contract", scopes).unwrap();
    let tokens = TokenStore::load(&engine).unwrap();
    let config = DaemonConfig {
        backup_root: tmp.path().join("backups"),
        ..DaemonConfig::default()
    };
    let app = router(AppState::new(engine, tokens, config));
    let ask = |method: &str, path: &str, body: Option<Value>| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {}", token.secret));
        if body.is_some() {
            request = request.header("content-type", "application/json");
        }
        let body = body.map_or(Body::empty(), |body| Body::from(body.to_string()));
        let (app, request) = (app.clone(), request.body(body).unwrap());
        let what = format!("{method} {path}");
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status().as_u16();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            assert!(status < 300, "{what}: {status} {body}");
            (status, body)
        }
    };
    let check = |value: &Value, fields: &str| {
        for field in fields.split(' ') {
            assert!(value.get(field).is_some(), "no {field} in {value}");
            assert!(DOCUMENT.contains(field), "docs/API.md: {field}");
        }
    };
    const OBJECT: &str = "name object_id version size content_hash mime_type lsn deduplicated";
    const ACCOUNT: &str =
        "id username role enabled deleted quota_bytes usage_bytes must_change_password";

    let (status, object) = ask("PUT", "/v1/objects/a/b.txt", Some(json!(1))).await;
    assert_eq!(status, 201);
    check(&object, OBJECT);
    ask("PUT", "/v1/objects/a/b.txt", Some(json!(2))).await;

    let (_, page) = ask("GET", "/v1/objects?limit=1", None).await;
    check(&page, "objects next_after names");
    let listed = "name size version content_hash mime_type created_at_unix_ms kind";
    check(&page["objects"][0], listed);

    let (_, versions) = ask("GET", "/v1/versions?name=a/b.txt", None).await;
    check(&versions, "name versions next_before");
    let version = "version size content_hash created_at_unix_ms current superseded_at_unix_ms \
                   expires_at_unix_ms";
    check(&versions["versions"][1], version);
    let old = json!({ "name": "a/b.txt", "version": 1 });
    let (status, object) = ask("POST", "/v1/versions/restore", Some(old)).await;
    assert_eq!(status, 201);
    check(&object, OBJECT);

    let name = json!({ "name": "a/b.txt" });
    assert_eq!(ask("DELETE", "/v1/objects/a/b.txt", None).await.0, 204);
    let (_, trash) = ask("GET", "/v1/trash", None).await;
    check(&trash, "objects next_after");
    check(
        &trash["objects"][0],
        "name deleted_at_unix_ms expires_at_unix_ms",
    );
    let restored = ask("POST", "/v1/trash/restore", Some(name)).await;
    assert_eq!(restored.0, 204);

    let (status, session) = ask(
        "POST",
        "/v1/uploads/sessions",
        Some(json!({ "name": "large" })),
    )
    .await;
    assert_eq!(status, 201);
    check(&session, "session_id name");
    let path = format!(
        "/v1/uploads/sessions/{}",
        session["session_id"].as_str().unwrap()
    );
    let (_, chunk) = ask("PUT", &format!("{path}/chunks/0"), Some(json!(3))).await;
    check(&chunk, "session_id seq hash len");
    let (_, session) = ask("GET", &path, None).await;
    let fields = "session_id name bytes chunk_count chunks created_at_unix_ms updated_at_unix_ms";
    check(&session, fields);
    check(&session["chunks"][0], "seq hash len");
    let (status, object) = ask("POST", &format!("{path}/commit"), None).await;
    assert_eq!(status, 201);
    check(&object, OBJECT);

    let login = json!({ "username": "ana", "password": "a-long-password" });
    let (_, login) = ask("POST", "/v1/auth/login", Some(login)).await;
    let who = "account_id username role must_change_password quota_bytes usage_bytes \
               old_version_bytes node_capacity_bytes node_used_bytes node_available_bytes \
               node_logical_usage_bytes csrf_token";
    check(&login, who);
    check(&login, "expires_at_unix_ms");
    check(&ask("GET", "/v1/auth/me", None).await.1, who);

    let (status, user) = ask("POST", "/v1/admin/users", Some(json!({ "username": "bo" }))).await;
    assert_eq!(status, 201);
    check(&user, ACCOUNT);
    check(&user, "temporary_password");
    check(&ask("GET", "/v1/admin/users", None).await.1[0], ACCOUNT);
    let quota = json!({ "quota_bytes": 5 });
    check(
        &ask("POST", "/v1/admin/users/bo", Some(quota)).await.1,
        ACCOUNT,
    );
    let (_, user) = ask("DELETE", "/v1/admin/users/bo", None).await;
    check(&user, ACCOUNT);

    let minted = json!({ "label": "new", "username": "ana" });
    let (status, minted) = ask("POST", "/v1/admin/tokens", Some(minted)).await;
    assert_eq!(status, 201);
    let fields = "id kind label username scopes enabled";
    check(&minted, fields);
    check(&minted, "token");
    let (_, tokens) = ask("GET", "/v1/admin/tokens", None).await;
    check(&tokens["tokens"][0], fields);
    check(
        &ask("GET", "/v1/admin/audit", None).await.1,
        "events next_after",
    );

    let (status, link) = ask("POST", "/v1/drop-tokens", Some(json!({ "label": "d" }))).await;
    assert_eq!(status, 201);
    let fields = "id label prefix created_at_unix_ms expires_at_unix_ms max_bytes bytes_uploaded";
    check(&link, fields);
    check(&ask("GET", "/v1/drop-tokens", None).await.1[0], fields);

    let health = "status role node_id uptime_seconds next_lsn uploads_in_flight durability";
    check(&ask("GET", "/v1/health", None).await.1, health);
    check(
        &ask("GET", "/v1/system/diagnostics", None).await.1,
        "status",
    );
    check(&ask("POST", "/v1/system/scrub", None).await.1, "clean");
    let backup = json!({ "name": "contract" });
    let (status, job) = ask("POST", "/v1/system/backups", Some(backup)).await;
    assert_eq!(status, 202);
    check(&job, "job_id status");
}
