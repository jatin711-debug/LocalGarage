//! Cross-account authorization.
//!
//! Every member's library lives under `users/<account id>/`. These tests try
//! to cross that boundary from every surface a member or a Drop link holder
//! can reach, and check that administration stays with administrators and
//! that browser sessions cannot mutate without their CSRF token.

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{create_account, mint_drop_token, mint_user_token, TokenStore};
use lg_daemon::{router, AppState, DaemonConfig};
use serde_json::{json, Value};
use tower::ServiceExt;

const ALICE_PASSWORD: &str = "alice-password-123";
const ADMIN_PASSWORD: &str = "admin-password-123";
/// Alice's quota, small enough for a Drop test to run into it.
const ALICE_QUOTA: u64 = 64 * 1024;

struct Harness {
    _tmp: tempfile::TempDir,
    app: axum::Router,
    alice: String,
    alice_id: String,
    bob: String,
    admin: String,
    /// A Drop link with an empty prefix: names land at the namespace root.
    open_drop: String,
    /// A Drop link an administrator pointed into Alice's library.
    alice_drop: String,
}

fn harness() -> Harness {
    harness_with_config(DaemonConfig::default())
}

fn harness_with_config(daemon_config: DaemonConfig) -> Harness {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    let config = EngineConfig {
        free_bytes_floor: 0,
        free_fraction_floor: 0.0,
        ..EngineConfig::default()
    };
    let (mut engine, _) = Engine::open(tmp.path(), PlatformDurability, config).unwrap();
    let alice = create_account(
        &mut engine,
        "alice",
        ALICE_PASSWORD,
        "member",
        Some(ALICE_QUOTA),
    )
    .unwrap();
    let bob = create_account(&mut engine, "bob", "bob-password-1234", "member", None).unwrap();
    let admin = create_account(&mut engine, "root", ADMIN_PASSWORD, "admin", None).unwrap();
    let scopes = vec!["objects:read".to_string(), "objects:write".to_string()];
    let alice_token = mint_user_token(&mut engine, &alice, "alice", scopes.clone())
        .unwrap()
        .secret;
    let bob_token = mint_user_token(&mut engine, &bob, "bob", scopes.clone())
        .unwrap()
        .secret;
    let admin_token = mint_user_token(&mut engine, &admin, "root", scopes)
        .unwrap()
        .secret;
    let open_drop = mint_drop_token(&mut engine, "open", "", 3600, None).unwrap();
    let alice_drop = mint_drop_token(
        &mut engine,
        "alice inbox",
        &format!("users/{}/inbox", alice.id),
        3600,
        None,
    )
    .unwrap();
    let tokens = TokenStore::load(&engine).unwrap();
    let state = AppState::new(engine, tokens, daemon_config);
    Harness {
        _tmp: tmp,
        app: router(state),
        alice: alice_token,
        alice_id: alice.id,
        bob: bob_token,
        admin: admin_token,
        open_drop: open_drop.id,
        alice_drop: alice_drop.id,
    }
}

/// Who a request is sent as.
#[derive(Clone, Copy)]
enum As<'a> {
    Bearer(&'a str),
    /// A browser session: the cookie, and the CSRF token if it is echoed.
    Browser(&'a str, Option<&'a str>),
    Nobody,
}

fn request(who: As<'_>, method: &str, path: &str, body: impl Into<Body>) -> Request<Body> {
    let body = body.into();
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    match who {
        As::Bearer(token) => builder = builder.header("authorization", format!("Bearer {token}")),
        As::Browser(cookie, csrf) => {
            builder = builder.header("cookie", cookie);
            if let Some(csrf) = csrf {
                builder = builder.header("x-csrf-token", csrf);
            }
        }
        As::Nobody => {}
    }
    builder.body(body).unwrap()
}

async fn raw(app: &axum::Router, request: Request<Body>) -> (StatusCode, Bytes) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    (
        status,
        response.into_body().collect().await.unwrap().to_bytes(),
    )
}

async fn send(app: &axum::Router, request: Request<Body>) -> (StatusCode, Value) {
    let (status, bytes) = raw(app, request).await;
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn status(app: &axum::Router, request: Request<Body>) -> StatusCode {
    raw(app, request).await.0
}

async fn put(h: &Harness, token: &str, name: &str, bytes: &[u8]) -> StatusCode {
    let request = Request::builder()
        .method("PUT")
        .uri(format!("/v1/objects/{name}"))
        .header("authorization", format!("Bearer {token}"))
        .header("content-length", bytes.len())
        .body(Body::from(bytes.to_vec()))
        .unwrap();
    status(&h.app, request).await
}

async fn get(h: &Harness, token: &str, name: &str) -> (StatusCode, Bytes) {
    raw(
        &h.app,
        request(
            As::Bearer(token),
            "GET",
            &format!("/v1/objects/{name}"),
            Body::empty(),
        ),
    )
    .await
}

async fn names(h: &Harness, token: &str, path: &str) -> Vec<String> {
    let (code, body) = send(
        &h.app,
        request(As::Bearer(token), "GET", path, Body::empty()),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{path}: {body}");
    body["objects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|object| object["name"].as_str().unwrap().to_string())
        .collect()
}

/// A real image, so a thumbnail can be produced for its owner.
fn png() -> Vec<u8> {
    let image = image::RgbImage::from_pixel(4, 4, image::Rgb([200, 30, 30]));
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

async fn drop_upload(h: &Harness, drop: &str, name: &str, bytes: &[u8]) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/drop/{drop}/upload"))
        .header("x-lg-file-name", name)
        .header("content-length", bytes.len())
        .body(Body::from(bytes.to_vec()))
        .unwrap();
    send(&h.app, request).await
}

async fn login(h: &Harness, username: &str, password: &str) -> (String, String) {
    let request = request(
        As::Nobody,
        "POST",
        "/v1/auth/login",
        json!({ "username": username, "password": password }).to_string(),
    );
    let response = h.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap();
    (cookie, body["csrf_token"].as_str().unwrap().to_string())
}

// ---- objects ----

#[tokio::test]
async fn login_and_logout_use_the_configured_cookie_transport() {
    for (allow_insecure_cookies, tls, expect_secure) in [
        (false, false, true),
        (true, false, false),
        (true, true, true),
    ] {
        let h = harness_with_config(DaemonConfig {
            allow_insecure_cookies,
            tls: tls.then(|| lg_daemon::tls::TlsConfig::new("unused-cert", "unused-key")),
            ..DaemonConfig::default()
        });
        for (path, body) in [
            (
                "/v1/auth/login",
                json!({"username":"alice", "password":ALICE_PASSWORD}).to_string(),
            ),
            ("/v1/auth/logout", String::new()),
        ] {
            let mut request = request(As::Nobody, "POST", path, body);
            request
                .headers_mut()
                .insert("x-forwarded-proto", "http".parse().unwrap());
            let response = h.app.clone().oneshot(request).await.unwrap();
            assert!(response.status().is_success());
            let attrs: Vec<_> = response.headers()["set-cookie"]
                .to_str()
                .unwrap()
                .split("; ")
                .collect();
            assert_eq!(attrs.contains(&"Secure"), expect_secure, "{path}");
            assert!(attrs.contains(&"HttpOnly"));
        }
    }
}

#[tokio::test]
async fn a_member_cannot_read_list_delete_or_overwrite_another_members_objects() {
    let h = harness();
    let alice_path = format!("users/{}/notes/secret.txt", h.alice_id);
    assert_eq!(
        put(&h, &h.alice, "notes/secret.txt", b"alice's secret").await,
        StatusCode::CREATED
    );

    for name in ["notes/secret.txt", alice_path.as_str()] {
        assert_eq!(
            get(&h, &h.bob, name).await.0,
            StatusCode::NOT_FOUND,
            "{name}"
        );
        let head = request(
            As::Bearer(&h.bob),
            "HEAD",
            &format!("/v1/objects/{name}"),
            Body::empty(),
        );
        assert_eq!(status(&h.app, head).await, StatusCode::NOT_FOUND, "{name}");
        let delete = request(
            As::Bearer(&h.bob),
            "DELETE",
            &format!("/v1/objects/{name}"),
            Body::empty(),
        );
        assert_eq!(
            status(&h.app, delete).await,
            StatusCode::NOT_FOUND,
            "{name}"
        );
    }
    assert!(names(&h, &h.bob, "/v1/objects").await.is_empty());
    assert!(names(&h, &h.bob, "/v1/objects?prefix=notes/")
        .await
        .is_empty());
    assert!(names(&h, &h.bob, "/v1/objects?prefix=users/")
        .await
        .is_empty());

    // Bob's writes to the same spellings land in his own library.
    assert_eq!(
        put(&h, &h.bob, "notes/secret.txt", b"bob's").await,
        StatusCode::CREATED
    );
    assert_eq!(
        put(&h, &h.bob, &alice_path, b"bob's again").await,
        StatusCode::CREATED
    );

    let (code, bytes) = get(&h, &h.alice, "notes/secret.txt").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(&bytes[..], b"alice's secret");
    assert_eq!(
        names(&h, &h.alice, "/v1/objects").await,
        vec!["notes/secret.txt".to_string()]
    );
}

#[tokio::test]
async fn thumbnails_are_scoped_like_objects() {
    let h = harness();
    assert_eq!(
        put(&h, &h.alice, "photo.png", &png()).await,
        StatusCode::CREATED
    );
    let own = request(
        As::Bearer(&h.alice),
        "GET",
        "/v1/thumbnails/photo.png",
        Body::empty(),
    );
    assert_eq!(status(&h.app, own).await, StatusCode::OK);

    let alice_path = format!("users/{}/photo.png", h.alice_id);
    for name in ["photo.png", alice_path.as_str()] {
        let foreign = request(
            As::Bearer(&h.bob),
            "GET",
            &format!("/v1/thumbnails/{name}"),
            Body::empty(),
        );
        assert_eq!(
            status(&h.app, foreign).await,
            StatusCode::NOT_FOUND,
            "{name}"
        );
    }
}

// ---- Trash ----

#[tokio::test]
async fn trash_actions_stay_inside_the_callers_library() {
    let h = harness();
    for name in ["a.txt", "b.txt"] {
        assert_eq!(put(&h, &h.alice, name, b"alice").await, StatusCode::CREATED);
        let delete = request(
            As::Bearer(&h.alice),
            "DELETE",
            &format!("/v1/objects/{name}"),
            Body::empty(),
        );
        assert_eq!(status(&h.app, delete).await, StatusCode::NO_CONTENT);
    }

    assert!(names(&h, &h.bob, "/v1/trash").await.is_empty());
    let alice_path = format!("users/{}/a.txt", h.alice_id);
    for action in ["/v1/trash/restore", "/v1/trash/purge"] {
        for name in ["a.txt", alice_path.as_str()] {
            let request = request(
                As::Bearer(&h.bob),
                "POST",
                action,
                json!({ "name": name }).to_string(),
            );
            assert_eq!(
                status(&h.app, request).await,
                StatusCode::NOT_FOUND,
                "{action} {name}"
            );
        }
    }

    // Bob's bulk actions act on his own Trash only.
    for name in ["c.txt", "d.txt"] {
        assert_eq!(put(&h, &h.bob, name, b"bob").await, StatusCode::CREATED);
        let delete = request(
            As::Bearer(&h.bob),
            "DELETE",
            &format!("/v1/objects/{name}"),
            Body::empty(),
        );
        assert_eq!(status(&h.app, delete).await, StatusCode::NO_CONTENT);
    }
    let restore_all = request(
        As::Bearer(&h.bob),
        "POST",
        "/v1/trash/restore-all",
        Body::empty(),
    );
    assert_eq!(status(&h.app, restore_all).await, StatusCode::NO_CONTENT);
    let delete = request(
        As::Bearer(&h.bob),
        "DELETE",
        "/v1/objects/c.txt",
        Body::empty(),
    );
    assert_eq!(status(&h.app, delete).await, StatusCode::NO_CONTENT);
    let empty = request(As::Bearer(&h.bob), "DELETE", "/v1/trash", Body::empty());
    assert_eq!(status(&h.app, empty).await, StatusCode::NO_CONTENT);
    let empty_again = request(As::Bearer(&h.bob), "DELETE", "/v1/trash", Body::empty());
    assert_eq!(status(&h.app, empty_again).await, StatusCode::NOT_FOUND);

    let mut trash = names(&h, &h.alice, "/v1/trash").await;
    trash.sort();
    assert_eq!(trash, vec!["a.txt".to_string(), "b.txt".to_string()]);
    assert!(names(&h, &h.alice, "/v1/objects").await.is_empty());
    let restore = request(
        As::Bearer(&h.alice),
        "POST",
        "/v1/trash/restore",
        json!({ "name": "a.txt" }).to_string(),
    );
    assert_eq!(status(&h.app, restore).await, StatusCode::NO_CONTENT);
    assert_eq!(get(&h, &h.alice, "a.txt").await.0, StatusCode::OK);
}

// ---- upload sessions ----

#[tokio::test]
async fn an_upload_session_answers_only_to_its_creator() {
    let h = harness();
    let (code, body) = send(
        &h.app,
        request(
            As::Bearer(&h.alice),
            "POST",
            "/v1/uploads/sessions",
            json!({ "name": "big.bin" }).to_string(),
        ),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    let id = body["session_id"].as_str().unwrap().to_string();
    let chunk = |who: &str, seq: u32, bytes: &'static [u8]| {
        Request::builder()
            .method("PUT")
            .uri(format!("/v1/uploads/sessions/{id}/chunks/{seq}"))
            .header("authorization", format!("Bearer {who}"))
            .header("content-length", bytes.len())
            .body(Body::from(bytes))
            .unwrap()
    };
    assert!(status(&h.app, chunk(&h.alice, 0, b"first chunk "))
        .await
        .is_success());

    let session = format!("/v1/uploads/sessions/{id}");
    let commit = format!("/v1/uploads/sessions/{id}/commit");
    assert_eq!(
        status(&h.app, chunk(&h.bob, 1, b"bob's bytes")).await,
        StatusCode::NOT_FOUND
    );
    for (method, path) in [("GET", &session), ("POST", &commit), ("DELETE", &session)] {
        let foreign = request(As::Bearer(&h.bob), method, path, Body::empty());
        assert_eq!(
            status(&h.app, foreign).await,
            StatusCode::NOT_FOUND,
            "{method} {path}"
        );
    }

    assert!(status(&h.app, chunk(&h.alice, 1, b"second chunk"))
        .await
        .is_success());
    let own = request(As::Bearer(&h.alice), "POST", &commit, Body::empty());
    assert_eq!(status(&h.app, own).await, StatusCode::CREATED);
    let (code, bytes) = get(&h, &h.alice, "big.bin").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(&bytes[..], b"first chunk second chunk");
    assert_eq!(get(&h, &h.bob, "big.bin").await.0, StatusCode::NOT_FOUND);
}

// ---- Drop links ----

#[tokio::test]
async fn a_drop_link_cannot_name_its_way_into_an_account() {
    let h = harness();
    assert_eq!(
        put(&h, &h.alice, "evil.txt", b"alice's").await,
        StatusCode::CREATED
    );
    let escapes = [
        format!("users/{}/evil.txt", h.alice_id),
        format!("/users/{}/evil.txt", h.alice_id),
        format!("users%2F{}%2Fevil.txt", h.alice_id),
        format!("users\\{}\\evil.txt", h.alice_id),
        "users/anyone/evil.txt".to_string(),
    ];
    for name in &escapes {
        let (code, body) = drop_upload(&h, &h.open_drop, name, b"overwritten").await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{name}: {body}");
        assert_eq!(body["kind"], "drop_name_reserved", "{name}: {body}");
    }
    let (code, bytes) = get(&h, &h.alice, "evil.txt").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(&bytes[..], b"alice's");

    // Names outside the account namespace still work.
    let (code, body) = drop_upload(&h, &h.open_drop, "public/hello.txt", b"hello").await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    assert_eq!(body["name"], "public/hello.txt");
}

#[tokio::test]
async fn a_drop_link_pointed_into_an_account_spends_its_quota() {
    let h = harness();
    let (code, body) = drop_upload(&h, &h.alice_drop, "scan.pdf", &[7; 1024]).await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    let (code, bytes) = get(&h, &h.alice, "inbox/scan.pdf").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(bytes.len(), 1024);

    // Alice's quota is 64 KiB and 1 KiB is already used.
    let too_big = vec![7; ALICE_QUOTA as usize];
    let (code, body) = drop_upload(&h, &h.alice_drop, "huge.bin", &too_big).await;
    assert_eq!(code, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(
        get(&h, &h.alice, "inbox/huge.bin").await.0,
        StatusCode::NOT_FOUND
    );

    // An upload without a declared length cannot be admitted against a
    // bounded account.
    let request = Request::builder()
        .method("POST")
        .uri(format!("/drop/{}/upload", h.alice_drop))
        .header("x-lg-file-name", "streamed.bin")
        .body(Body::from(vec![1u8; 16]))
        .unwrap();
    assert_eq!(status(&h.app, request).await, StatusCode::LENGTH_REQUIRED);
}

#[tokio::test]
async fn drop_prefixes_are_validated_when_minted() {
    let h = harness();
    let mint = |prefix: String| {
        request(
            As::Bearer(&h.admin),
            "POST",
            "/v1/drop-tokens",
            json!({ "label": "test", "prefix": prefix }).to_string(),
        )
    };
    for prefix in [
        "../escape".to_string(),
        "drops/../users".to_string(),
        "drops//x".to_string(),
        "drops\\x".to_string(),
        "users".to_string(),
        "users/usr_doesnotexist/inbox".to_string(),
    ] {
        let (code, body) = send(&h.app, mint(prefix.clone())).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{prefix}: {body}");
        assert_eq!(body["kind"], "invalid_drop_prefix", "{prefix}: {body}");
    }
    let (code, body) = send(&h.app, mint(" /drops/ok/ ".to_string())).await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    assert_eq!(body["prefix"], "drops/ok");
    let (code, body) = send(&h.app, mint(format!("users/{}/inbox", h.alice_id))).await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
}

// ---- administration ----

#[tokio::test]
async fn a_member_cannot_administer_the_node() {
    let h = harness();
    let attempts: [(&str, &str, Body); 22] = [
        ("POST", "/v1/system/pack", Body::from("{}")),
        ("POST", "/v1/system/scrub", Body::empty()),
        ("POST", "/v1/system/gc", Body::from("{}")),
        ("POST", "/v1/system/compact", Body::from("{}")),
        ("POST", "/v1/system/promote", Body::empty()),
        (
            "POST",
            "/v1/system/backups",
            Body::from(r#"{"name":"stolen"}"#),
        ),
        ("GET", "/v1/system/backups/anything", Body::empty()),
        ("GET", "/v1/system/diagnostics", Body::empty()),
        ("GET", "/v1/metrics", Body::empty()),
        ("GET", "/v1/admin/users", Body::empty()),
        (
            "POST",
            "/v1/admin/users",
            Body::from(r#"{"username":"eve"}"#),
        ),
        (
            "POST",
            "/v1/admin/users/alice",
            Body::from(r#"{"enabled":false}"#),
        ),
        ("DELETE", "/v1/admin/users/alice", Body::empty()),
        (
            "POST",
            "/v1/admin/users/alice/password",
            Body::from(r#"{"password":"replacement-password"}"#),
        ),
        ("POST", "/v1/admin/users/alice/tokens/revoke", Body::empty()),
        ("GET", "/v1/admin/audit", Body::empty()),
        ("GET", "/v1/drop-tokens", Body::empty()),
        ("POST", "/v1/drop-tokens", Body::from(r#"{"label":"mine"}"#)),
        ("DELETE", "/v1/drop-tokens/anything", Body::empty()),
        ("GET", "/v1/admin/tokens", Body::empty()),
        (
            "POST",
            "/v1/admin/tokens",
            Body::from(r#"{"label":"mine","kind":"node"}"#),
        ),
        ("DELETE", "/v1/admin/tokens/node:any", Body::empty()),
    ];
    for (method, path, body) in attempts {
        let (code, response) = send(&h.app, request(As::Bearer(&h.bob), method, path, body)).await;
        assert_eq!(code, StatusCode::FORBIDDEN, "{method} {path}: {response}");
    }
    // Alice was neither disabled nor locked out by any of it.
    assert_eq!(
        put(&h, &h.alice, "still-here.txt", b"ok").await,
        StatusCode::CREATED
    );

    let me = |token: &str| request(As::Bearer(token), "GET", "/v1/auth/me", Body::empty());
    let (code, member) = send(&h.app, me(&h.bob)).await;
    assert_eq!(code, StatusCode::OK);
    let (_, admin) = send(&h.app, me(&h.admin)).await;
    for field in [
        "node_capacity_bytes",
        "node_used_bytes",
        "node_available_bytes",
        "node_logical_usage_bytes",
    ] {
        assert!(member[field].is_null(), "{field} leaked to a member");
        assert!(!admin[field].is_null(), "{field} missing for an admin");
    }
}

// ---- browser sessions ----

#[tokio::test]
async fn browser_mutations_need_the_csrf_token_and_stay_in_their_library() {
    let h = harness();
    let (cookie, csrf) = login(&h, "alice", ALICE_PASSWORD).await;
    // Alice's account is bounded, so uploads declare their length.
    let put_as = |who: As<'_>| {
        let mut put = request(who, "PUT", "/v1/objects/web.txt", Body::from("from web"));
        put.headers_mut()
            .insert("content-length", "from web".len().into());
        put
    };

    let (code, body) = send(&h.app, put_as(As::Browser(&cookie, None))).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["kind"], "csrf_required");
    let (code, body) = send(&h.app, put_as(As::Browser(&cookie, Some("wrong")))).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
    let (code, body) = send(&h.app, put_as(As::Browser(&cookie, Some(&csrf)))).await;
    assert_eq!(code, StatusCode::CREATED, "{body}");

    // Reads need no CSRF token, and see only Alice's library.
    let read = |name: &str| {
        request(
            As::Browser(&cookie, None),
            "GET",
            &format!("/v1/objects/{name}"),
            Body::empty(),
        )
    };
    assert_eq!(status(&h.app, read("web.txt")).await, StatusCode::OK);
    assert_eq!(
        put(&h, &h.bob, "bobs.txt", b"bob's").await,
        StatusCode::CREATED
    );
    assert_eq!(
        status(&h.app, read("bobs.txt")).await,
        StatusCode::NOT_FOUND
    );

    // Cookie deletes need the token too.
    let delete = request(
        As::Browser(&cookie, None),
        "DELETE",
        "/v1/objects/web.txt",
        Body::empty(),
    );
    assert_eq!(status(&h.app, delete).await, StatusCode::FORBIDDEN);
    assert_eq!(status(&h.app, read("web.txt")).await, StatusCode::OK);
}

#[tokio::test]
async fn an_administrators_browser_cannot_be_made_to_scrub_without_csrf() {
    let h = harness();
    let (cookie, csrf) = login(&h, "root", ADMIN_PASSWORD).await;
    let scrub = |csrf: Option<&str>| {
        request(
            As::Browser(&cookie, csrf),
            "POST",
            "/v1/system/scrub",
            Body::empty(),
        )
    };
    let (code, body) = send(&h.app, scrub(None)).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["kind"], "csrf_required");
    let (code, body) = send(&h.app, scrub(Some(&csrf))).await;
    assert_eq!(code, StatusCode::OK, "{body}");

    // Bearer callers (CLI, TUI, SDKs) carry no CSRF token and need none.
    let bearer = request(
        As::Bearer(&h.admin),
        "POST",
        "/v1/system/scrub",
        Body::empty(),
    );
    assert_eq!(status(&h.app, bearer).await, StatusCode::OK);
}

/// `?fresh=true` forces a full scrub. A cross-site page can make an
/// administrator's browser navigate there with its cookie, so from a browser
/// session it needs the CSRF token, as the scrub route does.
#[tokio::test]
async fn an_administrators_browser_cannot_be_made_to_run_a_fresh_diagnostic_scan() {
    let h = harness();
    let (cookie, csrf) = login(&h, "root", ADMIN_PASSWORD).await;
    let fresh = |who: As<'_>| {
        request(
            who,
            "GET",
            "/v1/system/diagnostics?fresh=true",
            Body::empty(),
        )
    };

    let (code, body) = send(&h.app, fresh(As::Browser(&cookie, None))).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["kind"], "csrf_required");
    let (code, body) = send(&h.app, fresh(As::Browser(&cookie, Some(&csrf)))).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(
        status(&h.app, fresh(As::Bearer(&h.admin))).await,
        StatusCode::OK
    );

    // The cached view stays a plain read.
    let cached = request(
        As::Browser(&cookie, None),
        "GET",
        "/v1/system/diagnostics",
        Body::empty(),
    );
    assert_eq!(status(&h.app, cached).await, StatusCode::OK);
}

/// Only a bearer credential exempts a mutation from the CSRF check. A
/// browser behind a proxy that adds Basic credentials still authenticates by
/// its cookie, and a cross-site request carries that cookie.
#[tokio::test]
async fn a_non_bearer_authorization_header_does_not_skip_the_csrf_check() {
    let h = harness();
    let (cookie, csrf) = login(&h, "alice", ALICE_PASSWORD).await;
    let delete = |csrf: Option<&str>| {
        let mut delete = request(
            As::Browser(&cookie, csrf),
            "DELETE",
            "/v1/objects/kept.txt",
            Body::empty(),
        );
        use base64::Engine as _;
        let example = base64::engine::general_purpose::STANDARD.encode("fixture:unused");
        delete
            .headers_mut()
            .insert("authorization", format!("Basic {example}").parse().unwrap());
        delete
    };
    assert_eq!(
        put(&h, &h.alice, "kept.txt", b"kept").await,
        StatusCode::CREATED
    );

    let (code, body) = send(&h.app, delete(None)).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["kind"], "csrf_required");
    assert_eq!(get(&h, &h.alice, "kept.txt").await.0, StatusCode::OK);
    assert_eq!(
        status(&h.app, delete(Some(&csrf))).await,
        StatusCode::NO_CONTENT
    );
}

/// Names are stored as `users/<account>/…`. An account id is random hex, so a
/// search that matched it would now and then return the whole library.
#[tokio::test]
async fn searching_names_ignores_the_hidden_account_folder() {
    let h = harness();
    assert_eq!(
        put(&h, &h.alice, "beach.png", b"sand").await,
        StatusCode::CREATED
    );
    for (query, expected) in [
        ("BEACH", json!(["beach.png"])),
        ("users", json!([])),
        (h.alice_id.as_str(), json!([])),
    ] {
        let uri = format!("/v1/objects?q={query}");
        let (_, body) = send(
            &h.app,
            request(As::Bearer(&h.alice), "GET", &uri, Body::empty()),
        )
        .await;
        assert_eq!(body["names"], expected, "{query}");
    }
}

#[tokio::test]
async fn metrics_need_an_administrator() {
    let h = harness();
    let metrics = |who| request(who, "GET", "/v1/metrics", Body::empty());
    assert_eq!(
        status(&h.app, metrics(As::Nobody)).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status(&h.app, metrics(As::Bearer(&h.bob))).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status(&h.app, metrics(As::Bearer(&h.admin))).await,
        StatusCode::OK
    );
}

/// An administrator who sets someone's password knows it, so it only lets the
/// account holder in far enough to choose another. Their own stays as chosen.
#[tokio::test]
async fn a_password_set_by_an_administrator_must_be_replaced() {
    let h = harness();
    let reset = |name: &str, password: &str| {
        request(
            As::Bearer(&h.admin),
            "POST",
            &format!("/v1/admin/users/{name}/password"),
            json!({ "password": password }).to_string(),
        )
    };
    let list = |cookie: &str| {
        request(
            As::Browser(cookie, None),
            "GET",
            "/v1/objects",
            Body::empty(),
        )
    };

    let (code, body) = send(&h.app, reset("alice", "set-by-the-admin-1")).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["must_change_password"], true);
    let (cookie, csrf) = login(&h, "alice", "set-by-the-admin-1").await;
    let (code, body) = send(&h.app, list(&cookie)).await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    assert_eq!(body["kind"], "password_reset_required");

    let change = request(
        As::Browser(&cookie, Some(&csrf)),
        "POST",
        "/v1/auth/password",
        json!({ "password": "chosen-by-alice-1" }).to_string(),
    );
    assert_eq!(status(&h.app, change).await, StatusCode::OK);
    assert_eq!(status(&h.app, list(&cookie)).await, StatusCode::OK);

    let (code, body) = send(&h.app, reset("ROOT", "chosen-by-the-admin-2")).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["must_change_password"], false);
    let (cookie, _) = login(&h, "root", "chosen-by-the-admin-2").await;
    assert_eq!(status(&h.app, list(&cookie)).await, StatusCode::OK);
}

/// Whoever else signed in with a temporary password loses that session when
/// the account holder replaces the password; the session that replaced it
/// stays signed in.
#[tokio::test]
async fn replacing_a_temporary_password_signs_out_every_other_session() {
    let h = harness();
    let (code, body) = send(
        &h.app,
        request(
            As::Bearer(&h.admin),
            "POST",
            "/v1/admin/users",
            json!({ "username": "carol" }).to_string(),
        ),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    assert_eq!(body["must_change_password"], true);
    let temporary = body["temporary_password"].as_str().unwrap().to_string();

    // Someone who learned the temporary password signs in first.
    let (intruder, _) = login(&h, "carol", &temporary).await;
    let (cookie, csrf) = login(&h, "carol", &temporary).await;
    let (code, body) = send(
        &h.app,
        request(
            As::Browser(&cookie, Some(&csrf)),
            "POST",
            "/v1/auth/password",
            json!({ "password": "carol-chosen-password-1" }).to_string(),
        ),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["must_change_password"], false);

    let me = |cookie: &str| {
        request(
            As::Browser(cookie, None),
            "GET",
            "/v1/auth/me",
            Body::empty(),
        )
    };
    assert_eq!(
        status(&h.app, me(&intruder)).await,
        StatusCode::UNAUTHORIZED
    );
    let listing = request(
        As::Browser(&intruder, None),
        "GET",
        "/v1/objects",
        Body::empty(),
    );
    assert_eq!(status(&h.app, listing).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status(&h.app, me(&cookie)).await, StatusCode::OK);
}

/// File names come from the uploader's disk, and the Drop page lists them on
/// the daemon's origin: they must be inserted as text, not markup.
#[tokio::test]
async fn the_drop_page_inserts_file_names_as_text() {
    let h = harness();
    let (code, page) = raw(
        &h.app,
        request(
            As::Nobody,
            "GET",
            &format!("/drop/{}", h.open_drop),
            Body::empty(),
        ),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let page = String::from_utf8(page.to_vec()).unwrap();
    assert!(page.contains("${escapeHtml(file.name)}"));
    assert!(!page.contains("${file.name}</span>"));
}

/// Refused account input is the caller's mistake (400), and an unknown
/// account is 404: neither is a server failure.
#[tokio::test]
async fn account_mistakes_are_client_errors() {
    let h = harness();
    let admin = |method: &str, path: &str, body: serde_json::Value| {
        request(As::Bearer(&h.admin), method, path, body.to_string())
    };
    for (body, why) in [
        (json!({ "username": "alice" }), "duplicate username"),
        (
            json!({ "username": "dave", "password": "short" }),
            "short password",
        ),
        (
            json!({ "username": "dave", "role": "owner" }),
            "unknown role",
        ),
        (
            json!({ "username": "no spaces allowed" }),
            "malformed username",
        ),
    ] {
        let (code, body) = send(&h.app, admin("POST", "/v1/admin/users", body)).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{why}: {body}");
        assert_eq!(body["kind"], "invalid_input", "{why}");
    }
    let (code, body) = send(
        &h.app,
        admin(
            "POST",
            "/v1/admin/users/nobody/password",
            json!({ "password": "long-enough-password" }),
        ),
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["kind"], "not_found");
}

#[tokio::test]
async fn the_drop_page_escapes_the_administrators_label() {
    let h = harness();
    let (code, body) = send(
        &h.app,
        request(
            As::Bearer(&h.admin),
            "POST",
            "/v1/drop-tokens",
            json!({ "label": "<script>alert(1)</script>", "prefix": "drops/<b>" }).to_string(),
        ),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().unwrap();
    let (code, page) = raw(
        &h.app,
        request(As::Nobody, "GET", &format!("/drop/{id}"), Body::empty()),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let page = String::from_utf8(page.to_vec()).unwrap();
    assert!(!page.contains("<script>alert(1)"), "label was not escaped");
    assert!(page.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(!page.contains("drops/<b>") && page.contains("drops/&lt;b&gt;"));
}

/// Credentials change on a running node: minted ones work at once, revoked
/// ones stop at once, and both survive a restart.
#[tokio::test]
async fn an_administrator_manages_tokens_on_a_running_node() {
    let h = harness();
    let mint = |body: serde_json::Value| {
        request(
            As::Bearer(&h.admin),
            "POST",
            "/v1/admin/tokens",
            body.to_string(),
        )
    };
    let list = |token: &str| request(As::Bearer(token), "GET", "/v1/admin/tokens", Body::empty());
    let revoke = |id: &str| {
        request(
            As::Bearer(&h.admin),
            "DELETE",
            &format!("/v1/admin/tokens/{id}"),
            Body::empty(),
        )
    };

    let (code, node) = send(
        &h.app,
        mint(json!({ "label": "backup / box", "kind": "node" })),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{node}");
    assert_eq!(node["id"], "node:backup / box");
    let node_secret = node["token"].as_str().unwrap();
    let (code, phone) = send(
        &h.app,
        mint(json!({ "label": "phone", "username": "alice" })),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{phone}");
    let phone_secret = phone["token"].as_str().unwrap();
    assert_eq!(
        put(&h, phone_secret, "from-phone.txt", b"hi").await,
        StatusCode::CREATED
    );

    let (code, listing) = send(&h.app, list(node_secret)).await;
    assert_eq!(code, StatusCode::OK, "{listing}");
    let text = listing.to_string();
    assert!(text.contains("backup / box") && text.contains("phone"));
    for secret in [node_secret, phone_secret] {
        assert!(!text.contains(secret), "a secret is shown only once");
        let hash = lg_core::Blake3::of(secret.as_bytes()).to_hex();
        assert!(!text.contains(&hash), "{text}");
    }

    // A second credential under the same label would cut off the first.
    for (body, why) in [
        (json!({ "label": "backup / box", "kind": "node" }), "taken"),
        (json!({ "label": "  ", "kind": "node" }), "empty"),
        (json!({ "label": "x" }), "no account"),
        (
            json!({ "label": "x", "kind": "node", "username": "alice" }),
            "account on a node token",
        ),
    ] {
        let (code, body) = send(&h.app, mint(body)).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{why}: {body}");
    }
    let (code, _) = send(&h.app, mint(json!({ "label": "x", "username": "nobody" }))).await;
    assert_eq!(code, StatusCode::NOT_FOUND);

    assert_eq!(
        status(&h.app, revoke("node:backup%20%2F%20box")).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        status(&h.app, list(node_secret)).await,
        StatusCode::UNAUTHORIZED
    );
    let phone_id = phone["id"].as_str().unwrap();
    assert_eq!(
        status(&h.app, revoke(phone_id)).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        put(&h, phone_secret, "again.txt", b"hi").await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status(&h.app, revoke("node:never%20existed")).await,
        StatusCode::NOT_FOUND
    );

    // The browser needs its CSRF token for these, as for any mutation.
    let (cookie, _) = login(&h, "root", ADMIN_PASSWORD).await;
    let forged = request(
        As::Browser(&cookie, None),
        "POST",
        "/v1/admin/tokens",
        json!({ "label": "forged", "kind": "node" }).to_string(),
    );
    assert_eq!(status(&h.app, forged).await, StatusCode::FORBIDDEN);

    let root = h._tmp.path().to_path_buf();
    let Harness { _tmp, app, .. } = h;
    drop(app);
    let (engine, _) = Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
    let tokens = TokenStore::load(&engine).unwrap();
    let node_secret = node["token"].as_str().unwrap();
    assert!(tokens.principal_for_token(node_secret).is_none());
    assert!(tokens
        .principal_for_token(phone["token"].as_str().unwrap())
        .is_none());
}

#[tokio::test]
async fn a_revoked_drop_link_accepts_nothing_more() {
    let h = harness();
    let upload = || {
        Request::builder()
            .method("POST")
            .uri(format!("/drop/{}/upload", h.open_drop))
            .header("x-lg-file-name", "a.bin")
            .header("content-length", "3")
            .body(Body::from("abc"))
            .unwrap()
    };
    assert_eq!(status(&h.app, upload()).await, StatusCode::CREATED);
    let revoke = || {
        request(
            As::Bearer(&h.admin),
            "DELETE",
            &format!("/v1/drop-tokens/{}", h.open_drop),
            Body::empty(),
        )
    };
    assert_eq!(status(&h.app, revoke()).await, StatusCode::NO_CONTENT);
    assert!(!status(&h.app, upload()).await.is_success());
    assert_eq!(status(&h.app, revoke()).await, StatusCode::NOT_FOUND);

    // A lifetime that does not fit is refused instead of wrapping around.
    let endless = request(
        As::Bearer(&h.admin),
        "POST",
        "/v1/drop-tokens",
        json!({ "label": "x", "prefix": "", "expires_in_secs": u64::MAX }).to_string(),
    );
    assert_eq!(status(&h.app, endless).await, StatusCode::BAD_REQUEST);
}

/// Deleting an account and turning it on again used to bring back its old
/// password.
#[tokio::test]
async fn a_deleted_account_comes_back_only_with_a_new_password() {
    let h = harness();
    let admin = |method: &str, path: &str, body: Value| {
        let path = format!("/v1/admin/users{path}");
        request(As::Bearer(&h.admin), method, &path, body.to_string())
    };
    let sign_in = |password: &str| {
        let body = json!({ "username": "alice", "password": password }).to_string();
        request(As::Nobody, "POST", "/v1/auth/login", body)
    };

    let (code, body) = send(&h.app, admin("DELETE", "/alice", json!({}))).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(
        (&body["enabled"], &body["deleted"]),
        (&json!(false), &json!(true))
    );
    let (_, users) = send(&h.app, admin("GET", "", json!({}))).await;
    let mut users = users.as_array().unwrap().iter();
    assert_eq!(users.find(|user| user["username"] == "alice"), Some(&body));

    let (code, body) = send(&h.app, admin("POST", "/alice", json!({ "enabled": true }))).await;
    assert_eq!(
        (code, &body["kind"]),
        (StatusCode::BAD_REQUEST, &json!("invalid_input"))
    );
    assert_eq!(
        status(&h.app, sign_in(ALICE_PASSWORD)).await,
        StatusCode::UNAUTHORIZED
    );

    let new = json!({ "password": "a-new-password-1" });
    let (code, body) = send(&h.app, admin("POST", "/alice/password", new)).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(
        (&body["enabled"], &body["deleted"]),
        (&json!(false), &json!(false))
    );
    let (code, body) = send(&h.app, admin("POST", "/alice", json!({ "enabled": true }))).await;
    assert_eq!((code, &body["enabled"]), (StatusCode::OK, &json!(true)));
    assert_eq!(
        status(&h.app, sign_in(ALICE_PASSWORD)).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status(&h.app, sign_in("a-new-password-1")).await,
        StatusCode::OK
    );
}

/// A web page can send requests to a node on this machine, and read the answers
/// if its own name resolves to 127.0.0.1.
#[tokio::test]
async fn a_node_without_sign_in_answers_only_to_its_own_machine() {
    let open = harness_with_config(DaemonConfig {
        allow_anonymous: true,
        ..DaemonConfig::default()
    });
    let closed = harness();
    let ask = |h: &Harness, name: &str, value: &str| {
        let request = Request::get("/v1/objects")
            .header("authorization", format!("Bearer {}", h.admin))
            .header(name, value)
            .body(Body::empty())
            .unwrap();
        let app = h.app.clone();
        async move { status(&app, request).await }
    };
    for (name, value) in [
        ("host", "localhost:7700"),
        ("host", "127.0.0.1"),
        ("host", "[::1]:7700"),
        ("origin", "http://localhost:3001"),
    ] {
        assert_eq!(
            ask(&open, name, value).await,
            StatusCode::OK,
            "{name}: {value}"
        );
    }
    for (name, value) in [
        ("host", "evil.example"),
        ("host", "127.0.0.1.evil.example:7700"),
        ("host", "localhost.evil.example"),
        ("host", "192.168.1.5:7700"),
        ("host", ""),
        ("origin", "https://evil.example"),
        ("origin", "null"),
    ] {
        let code = ask(&open, name, value).await;
        assert_eq!(code, StatusCode::FORBIDDEN, "{name}: {value}");
        assert_eq!(
            ask(&closed, name, value).await,
            StatusCode::OK,
            "{name}: {value}"
        );
    }
}

/// Clients branch on `kind`, so every error has one, also those that never
/// reach a handler.
#[tokio::test]
async fn every_error_is_json_with_a_kind() {
    let h = harness_with_config(DaemonConfig {
        max_object_bytes: 1 << 20,
        ..DaemonConfig::default()
    });
    assert_eq!(
        put(&h, &h.alice, "small", b"1234").await,
        StatusCode::CREATED
    );
    let big = vec![0; (1 << 20) + 1];
    let quota = vec![0; ALICE_QUOTA as usize + 1];
    let json = |body: &str| (Some("application/json"), body.as_bytes().to_vec());
    for (method, path, (content_type, body), code, kind) in [
        ("GET", "/v1/nothing", (None, vec![]), 404, "not_found"),
        (
            "PATCH",
            "/v1/objects",
            (None, vec![]),
            405,
            "method_not_allowed",
        ),
        (
            "POST",
            "/v1/uploads/sessions",
            json("{"),
            400,
            "bad_request",
        ),
        (
            "POST",
            "/v1/uploads/sessions",
            json("{}"),
            400,
            "bad_request",
        ),
        (
            "POST",
            "/v1/uploads/sessions",
            (None, b"{}".to_vec()),
            415,
            "unsupported_media_type",
        ),
        (
            "GET",
            "/v1/objects?limit=many",
            (None, vec![]),
            400,
            "bad_request",
        ),
        (
            "GET",
            "/v1/objects?tag=pets",
            (None, vec![]),
            503,
            "embedder_disabled",
        ),
        ("PUT", "/v1/objects/big", (None, big), 413, "too_large"),
        (
            "PUT",
            "/v1/objects/big",
            (None, quota),
            413,
            "quota_exceeded",
        ),
    ] {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {}", h.alice))
            .header("content-length", body.len());
        if let Some(content_type) = content_type {
            request = request.header("content-type", content_type);
        }
        let request = request.body(Body::from(body)).unwrap();
        let (status, answer) = send(&h.app, request).await;
        assert_eq!(status.as_u16(), code, "{method} {path}: {answer}");
        assert_eq!(answer["kind"], kind, "{method} {path}");
        assert!(!answer["error"].as_str().unwrap().is_empty());
    }

    let request = Request::get("/v1/objects/small")
        .header("authorization", format!("Bearer {}", h.alice))
        .header("range", "bytes=9-")
        .body(Body::empty())
        .unwrap();
    let response = h.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(response.headers()["content-range"], "bytes */4");
    assert_eq!(response.headers()["content-type"], "application/json");
}
