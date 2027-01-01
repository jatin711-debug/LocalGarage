use axum::http::StatusCode;
use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{mint, TokenStore};
use lg_daemon::{router, AppState, DaemonConfig};
use lg_sdk::webdav::{serve_webdav, WebDavMount, MOUNT_USER};
use lg_sdk::{Client, VirtualFileSystem};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;

fn authenticated_http(mount: &WebDavMount) -> reqwest::Client {
    let url = format!("http://{}/", mount.addr);
    let request = reqwest::Client::new()
        .get(url)
        .basic_auth(MOUNT_USER, Some(&mount.password))
        .build()
        .unwrap();
    reqwest::Client::builder()
        .default_headers(request.headers().clone())
        .build()
        .unwrap()
}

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
    let mount = serve_webdav(vfs.clone(), "127.0.0.1:0".parse().unwrap(), false)
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(50)).await;

    let http_client = authenticated_http(&mount);
    let dav_url = format!("http://{}", mount.addr);
    let anonymous = reqwest::Client::new();
    let challenge = anonymous.get(&dav_url).send().await.unwrap();
    assert_eq!(challenge.status(), StatusCode::UNAUTHORIZED);
    let digest = challenge.headers()["www-authenticate"].to_str().unwrap();
    let mut prompt = digest_auth::parse(digest).unwrap();
    let context = digest_auth::AuthContext::new(MOUNT_USER, &mount.password[..], "/");
    let answer = prompt.respond(&context).unwrap().to_string();
    let second = prompt.respond(&context).unwrap().to_string();
    assert_eq!(
        anonymous
            .get(&dav_url)
            .header("authorization", second)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        anonymous
            .get(&dav_url)
            .header("authorization", &answer)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        anonymous
            .get(&dav_url)
            .header("authorization", &answer)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        anonymous
            .get(&dav_url)
            .basic_auth(MOUNT_USER, Some("invalid"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        http_client
            .get(&dav_url)
            .header("host", "example.invalid")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::MISDIRECTED_REQUEST
    );
    assert!(serve_webdav(vfs, "0.0.0.0:0".parse().unwrap(), false)
        .await
        .is_err());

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

struct Bridge {
    _tmp: tempfile::TempDir,
    dav: String,
    http: reqwest::Client,
    client: Client,
}

/// Daemon plus WebDAV bridge, authenticated as a member account with a
/// storage quota so every upload path must declare its length.
async fn spawn_bounded_bridge() -> Bridge {
    use lg_daemon::auth::{create_account, mint_user_token};

    let dir = tempdir().unwrap();
    init(dir.path()).unwrap();
    let config = EngineConfig {
        free_bytes_floor: 0,
        free_fraction_floor: 0.0,
        ..EngineConfig::default()
    };
    let (mut engine, _) = Engine::open(dir.path(), PlatformDurability, config).unwrap();
    let account = create_account(
        &mut engine,
        "davuser",
        "davuser-password-123",
        "member",
        Some(128 << 20),
    )
    .unwrap();
    let scopes = vec!["objects:read".to_string(), "objects:write".to_string()];
    let token = mint_user_token(&mut engine, &account, "dav", scopes)
        .unwrap()
        .secret;
    let tokens = TokenStore::load(&engine).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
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
    tokio::spawn(async move {
        let _ = axum::serve(listener, router(state)).await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = Client::with_token(format!("http://{addr}"), token).unwrap();
    let vfs = Arc::new(VirtualFileSystem::new(client.clone()));
    let mount = serve_webdav(vfs, "127.0.0.1:0".parse().unwrap(), false)
        .await
        .unwrap();
    Bridge {
        _tmp: dir,
        dav: format!("http://{}", mount.addr),
        http: authenticated_http(&mount),
        client,
    }
}

fn method(name: &str) -> reqwest::Method {
    reqwest::Method::from_bytes(name.as_bytes()).unwrap()
}

#[tokio::test]
async fn webdav_names_are_decoded_and_escaped_in_propfind() {
    let bridge = spawn_bounded_bridge().await;
    let http = &bridge.http;

    // "a&b <c>#1.txt" as a client puts it on the wire.
    let put = http
        .put(format!("{}/docs/a%26b%20%3Cc%3E%231.txt", bridge.dav))
        .body("escaped")
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), StatusCode::CREATED);
    assert_eq!(
        bridge.client.get("docs/a&b <c>#1.txt").await.unwrap(),
        b"escaped"
    );

    let propfind = http
        .request(method("PROPFIND"), format!("{}/docs/", bridge.dav))
        .header("Depth", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(propfind.status(), StatusCode::MULTI_STATUS);
    let xml = propfind.text().await.unwrap();
    assert!(
        xml.contains("<D:displayname>a&amp;b &lt;c&gt;#1.txt</D:displayname>"),
        "{xml}"
    );
    assert!(
        xml.contains("<D:href>/docs/a%26b%20%3Cc%3E%231.txt</D:href>"),
        "{xml}"
    );
    assert!(!xml.contains("a&b"), "raw ampersand leaked: {xml}");

    let get = http
        .get(format!("{}/docs/a%26b%20%3Cc%3E%231.txt", bridge.dav))
        .send()
        .await
        .unwrap();
    assert_eq!(get.status(), StatusCode::OK);
    assert_eq!(get.headers()["content-length"], "7");
    assert_eq!(get.text().await.unwrap(), "escaped");
}

#[tokio::test]
async fn webdav_put_copy_move_stream_with_length_for_bounded_accounts() {
    let bridge = spawn_bounded_bridge().await;
    let http = &bridge.http;
    let payload: Vec<u8> = (0..(3u32 << 20)).map(|i| (i % 253) as u8).collect();

    let put = http
        .put(format!("{}/media/clip.bin", bridge.dav))
        .body(payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), StatusCode::CREATED);

    let copy = http
        .request(method("COPY"), format!("{}/media/clip.bin", bridge.dav))
        .header(
            "Destination",
            format!("{}/media/copy%20one.bin", bridge.dav),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(copy.status(), StatusCode::CREATED);
    assert_eq!(
        bridge.client.get("media/copy one.bin").await.unwrap(),
        payload
    );

    let moved = http
        .request(
            method("MOVE"),
            format!("{}/media/copy%20one.bin", bridge.dav),
        )
        .header("Destination", format!("{}/media/moved.bin", bridge.dav))
        .send()
        .await
        .unwrap();
    assert_eq!(moved.status(), StatusCode::CREATED);
    assert_eq!(bridge.client.get("media/moved.bin").await.unwrap(), payload);
    assert!(bridge
        .client
        .head("media/copy one.bin")
        .await
        .unwrap()
        .is_none());

    let mkcol = http
        .request(method("MKCOL"), format!("{}/media/empty", bridge.dav))
        .send()
        .await
        .unwrap();
    assert_eq!(mkcol.status(), StatusCode::CREATED);
    assert!(bridge
        .client
        .head("media/empty/.lgkeep")
        .await
        .unwrap()
        .is_some());

    // The daemon rejects names over 1024 bytes; MKCOL must say so.
    let long = "x".repeat(1100);
    let mkcol = http
        .request(method("MKCOL"), format!("{}/{long}", bridge.dav))
        .send()
        .await
        .unwrap();
    assert_eq!(mkcol.status(), StatusCode::BAD_REQUEST);
}

fn lock_body(owner: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:lockinfo xmlns:D=\"DAV:\"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner><D:href>{owner}</D:href></D:owner></D:lockinfo>"
    )
}

#[tokio::test]
async fn webdav_locks_are_enforced() {
    let bridge = spawn_bounded_bridge().await;
    let http = &bridge.http;
    let target = format!("{}/locked/file.txt", bridge.dav);
    let put = http.put(&target).body("v1").send().await.unwrap();
    assert_eq!(put.status(), StatusCode::CREATED);

    let lock = http
        .request(method("LOCK"), &target)
        .header("Timeout", "Second-600")
        .body(lock_body("mailto:alice&amp;co@example.com"))
        .send()
        .await
        .unwrap();
    assert_eq!(lock.status(), StatusCode::OK);
    let token_header = lock.headers()["lock-token"].to_str().unwrap().to_string();
    let token = token_header
        .trim_start_matches('<')
        .trim_end_matches('>')
        .to_string();
    assert!(token.starts_with("urn:uuid:"));
    let xml = lock.text().await.unwrap();
    assert!(xml.contains(&format!("<D:href>{token}</D:href>")), "{xml}");
    assert!(xml.contains("<D:timeout>Second-600</D:timeout>"), "{xml}");
    assert!(
        xml.contains("<D:owner>mailto:alice&amp;co@example.com</D:owner>"),
        "{xml}"
    );

    // A second exclusive lock conflicts.
    let second = http
        .request(method("LOCK"), &target)
        .body(lock_body("mailto:bob@example.com"))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::LOCKED);

    // Writes without the token are refused and change nothing.
    let put = http.put(&target).body("intruder").send().await.unwrap();
    assert_eq!(put.status(), StatusCode::LOCKED);
    let delete = http.delete(&target).send().await.unwrap();
    assert_eq!(delete.status(), StatusCode::LOCKED);
    let moved = http
        .request(method("MOVE"), &target)
        .header("Destination", format!("{}/elsewhere.txt", bridge.dav))
        .send()
        .await
        .unwrap();
    assert_eq!(moved.status(), StatusCode::LOCKED);
    let other = format!("{}/other.txt", bridge.dav);
    assert_eq!(
        http.put(&other).body("o").send().await.unwrap().status(),
        StatusCode::CREATED
    );
    let copy_onto = http
        .request(method("COPY"), &other)
        .header("Destination", &target)
        .send()
        .await
        .unwrap();
    assert_eq!(copy_onto.status(), StatusCode::LOCKED);
    assert_eq!(bridge.client.get("locked/file.txt").await.unwrap(), b"v1");

    // The holder can write and refresh.
    let put = http
        .put(&target)
        .header("If", format!("(<{token}>)"))
        .body("v2")
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), StatusCode::CREATED);
    assert_eq!(bridge.client.get("locked/file.txt").await.unwrap(), b"v2");
    let refresh = http
        .request(method("LOCK"), &target)
        .header("If", format!("(<{token}>)"))
        .header("Timeout", "Second-120")
        .send()
        .await
        .unwrap();
    assert_eq!(refresh.status(), StatusCode::OK);
    assert!(refresh
        .text()
        .await
        .unwrap()
        .contains("<D:timeout>Second-120</D:timeout>"));

    // Unknown tokens cannot unlock; the real one can.
    let bogus = http
        .request(method("UNLOCK"), &target)
        .header(
            "Lock-Token",
            "<urn:uuid:00000000-0000-4000-8000-000000000000>",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(bogus.status(), StatusCode::CONFLICT);
    let unlock = http
        .request(method("UNLOCK"), &target)
        .header("Lock-Token", token_header)
        .send()
        .await
        .unwrap();
    assert_eq!(unlock.status(), StatusCode::NO_CONTENT);

    let put = http.put(&target).body("v3").send().await.unwrap();
    assert_eq!(put.status(), StatusCode::CREATED);
}

/// A stand-in daemon whose collection placeholders and deletes fail, to
/// prove the bridge reports partial failures instead of claiming success.
async fn spawn_failing_daemon() -> SocketAddr {
    use axum::extract::Path;
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;

    async fn list() -> axum::Json<serde_json::Value> {
        axum::Json(serde_json::json!({ "names": [], "objects": [], "next_after": null }))
    }
    async fn read(Path(_name): Path<String>) -> Response {
        ([("etag", "\"00\"")], "data").into_response()
    }
    async fn write(Path(name): Path<String>, body: axum::body::Bytes) -> Response {
        if name.ends_with(".lgkeep") {
            return (StatusCode::INSUFFICIENT_STORAGE, "disk full").into_response();
        }
        axum::Json(serde_json::json!({
            "name": name,
            "object_id": "00",
            "version": 1,
            "size": body.len(),
            "content_hash": "00",
            "lsn": 1,
        }))
        .into_response()
    }
    async fn remove(Path(_name): Path<String>) -> StatusCode {
        StatusCode::INTERNAL_SERVER_ERROR
    }

    let app = axum::Router::new()
        .route("/v1/objects", get(list))
        .route("/v1/objects/{*name}", get(read).put(write).delete(remove));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

#[tokio::test]
async fn webdav_reports_upstream_failures() {
    let daemon = spawn_failing_daemon().await;
    let vfs = Arc::new(VirtualFileSystem::new(
        Client::new(format!("http://{daemon}")).unwrap(),
    ));
    let mount = serve_webdav(vfs, "127.0.0.1:0".parse().unwrap(), false)
        .await
        .unwrap();
    let dav = format!("http://{}", mount.addr);
    let http = authenticated_http(&mount);

    let mkcol = http
        .request(method("MKCOL"), format!("{dav}/folder"))
        .send()
        .await
        .unwrap();
    assert_eq!(mkcol.status(), StatusCode::INSUFFICIENT_STORAGE);

    let moved = http
        .request(method("MOVE"), format!("{dav}/src.txt"))
        .header("Destination", format!("{dav}/dst.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(moved.status(), StatusCode::BAD_GATEWAY);
    assert!(moved
        .text()
        .await
        .unwrap()
        .contains("source could not be removed"));
}

#[tokio::test]
async fn webdav_moves_and_copies_whole_folders() {
    let bridge = spawn_bounded_bridge().await;
    let http = &bridge.http;
    for (name, body) in [
        ("album/one.txt", "first"),
        ("album/nested/two.txt", "second"),
        ("albumish.txt", "not inside the folder"),
    ] {
        bridge
            .client
            .put(name, body.as_bytes().to_vec())
            .await
            .unwrap();
    }

    let copy = http
        .request(method("COPY"), format!("{}/album", bridge.dav))
        .header("Destination", format!("{}/backup", bridge.dav))
        .send()
        .await
        .unwrap();
    assert_eq!(copy.status(), StatusCode::CREATED);
    assert_eq!(bridge.client.get("backup/one.txt").await.unwrap(), b"first");
    assert_eq!(
        bridge.client.get("backup/nested/two.txt").await.unwrap(),
        b"second"
    );
    assert!(bridge.client.head("album/one.txt").await.unwrap().is_some());
    assert!(bridge.client.head("backupish.txt").await.unwrap().is_none());

    let moved = http
        .request(method("MOVE"), format!("{}/album", bridge.dav))
        .header("Destination", format!("{}/renamed", bridge.dav))
        .send()
        .await
        .unwrap();
    assert_eq!(moved.status(), StatusCode::CREATED);
    assert_eq!(
        bridge.client.get("renamed/one.txt").await.unwrap(),
        b"first"
    );
    assert_eq!(
        bridge.client.get("renamed/nested/two.txt").await.unwrap(),
        b"second"
    );
    for gone in ["album/one.txt", "album/nested/two.txt"] {
        assert!(bridge.client.head(gone).await.unwrap().is_none(), "{gone}");
    }
    // A sibling that merely shares the prefix is untouched.
    assert_eq!(
        bridge.client.get("albumish.txt").await.unwrap(),
        b"not inside the folder"
    );

    // A folder cannot be moved into itself.
    let into_itself = http
        .request(method("MOVE"), format!("{}/renamed", bridge.dav))
        .header("Destination", format!("{}/renamed/inner", bridge.dav))
        .send()
        .await
        .unwrap();
    assert_eq!(into_itself.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn webdav_honours_the_overwrite_header() {
    let bridge = spawn_bounded_bridge().await;
    let http = &bridge.http;
    bridge
        .client
        .put("a.txt", b"source".to_vec())
        .await
        .unwrap();
    bridge
        .client
        .put("b.txt", b"destination".to_vec())
        .await
        .unwrap();

    let refused = http
        .request(method("COPY"), format!("{}/a.txt", bridge.dav))
        .header("Destination", format!("{}/b.txt", bridge.dav))
        .header("Overwrite", "F")
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::PRECONDITION_FAILED);
    assert_eq!(bridge.client.get("b.txt").await.unwrap(), b"destination");

    let replaced = http
        .request(method("MOVE"), format!("{}/a.txt", bridge.dav))
        .header("Destination", format!("{}/b.txt", bridge.dav))
        .header("Overwrite", "T")
        .send()
        .await
        .unwrap();
    assert_eq!(replaced.status(), StatusCode::NO_CONTENT);
    assert_eq!(bridge.client.get("b.txt").await.unwrap(), b"source");
    assert!(bridge.client.head("a.txt").await.unwrap().is_none());

    // Replacing a folder leaves exactly the source's contents behind.
    bridge
        .client
        .put("src/keep.txt", b"new".to_vec())
        .await
        .unwrap();
    bridge
        .client
        .put("dst/keep.txt", b"old".to_vec())
        .await
        .unwrap();
    bridge
        .client
        .put("dst/stale.txt", b"old".to_vec())
        .await
        .unwrap();
    let folder = http
        .request(method("MOVE"), format!("{}/src", bridge.dav))
        .header("Destination", format!("{}/dst", bridge.dav))
        .send()
        .await
        .unwrap();
    assert_eq!(folder.status(), StatusCode::NO_CONTENT);
    assert_eq!(bridge.client.get("dst/keep.txt").await.unwrap(), b"new");
    assert!(bridge.client.head("dst/stale.txt").await.unwrap().is_none());
}

#[tokio::test]
async fn webdav_reports_real_dates_and_streams_ranges() {
    let bridge = spawn_bounded_bridge().await;
    let http = &bridge.http;
    let payload: Vec<u8> = (0..(1u32 << 20)).map(|i| (i % 251) as u8).collect();
    bridge
        .client
        .put("clip.bin", payload.clone())
        .await
        .unwrap();

    let listing = http
        .request(method("PROPFIND"), format!("{}/", bridge.dav))
        .header("Depth", "1")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let modified = listing
        .split("<D:getlastmodified>")
        .nth(1)
        .and_then(|rest| rest.split('<').next())
        .unwrap();
    assert!(modified.ends_with(" GMT"), "{modified}");
    assert!(!modified.contains("1970"), "{modified}");
    let created = listing
        .split("<D:creationdate>")
        .nth(1)
        .and_then(|rest| rest.split('<').next())
        .unwrap();
    assert!(
        created.len() == 20 && created.ends_with('Z') && created.as_bytes()[10] == b'T',
        "{created}"
    );

    let range = http
        .get(format!("{}/clip.bin", bridge.dav))
        .header("Range", "bytes=1000-1999")
        .send()
        .await
        .unwrap();
    assert_eq!(range.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        range.headers()["content-range"],
        format!("bytes 1000-1999/{}", payload.len())
    );
    assert_eq!(range.headers()["content-length"], "1000");
    assert_eq!(range.bytes().await.unwrap().as_ref(), &payload[1000..2000]);

    let tail = http
        .get(format!("{}/clip.bin", bridge.dav))
        .header("Range", "bytes=-10")
        .send()
        .await
        .unwrap();
    assert_eq!(tail.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        tail.bytes().await.unwrap().as_ref(),
        &payload[payload.len() - 10..]
    );
}

/// `curl -C -` asks for everything from where it stopped. It used to get 16 MiB
/// and take that for the rest of the file.
#[tokio::test]
async fn webdav_resumes_a_download_to_the_end_and_only_of_the_same_file() {
    let bridge = spawn_bounded_bridge().await;
    let big: Vec<u8> = (0..20u32 << 20).map(|i| (i % 251) as u8).collect();
    bridge.client.put("big", big.clone()).await.unwrap();
    let url = format!("{}/big", bridge.dav);
    let whole = bridge.http.get(&url).send().await.unwrap();
    let etag = whole.headers()["etag"].clone();
    let head = bridge.http.head(&url).send().await.unwrap();
    assert_eq!(head.headers()["etag"], etag);

    let resume = || {
        let request = bridge.http.get(&url).header("If-Range", etag.clone());
        request.header("Range", "bytes=1000-")
    };
    let rest = resume().send().await.unwrap();
    assert_eq!(rest.status(), StatusCode::PARTIAL_CONTENT);
    assert!(rest.bytes().await.unwrap() == big[1000..]);

    // Longer than the listing the bridge has seen, and another file by now.
    let other: Vec<u8> = big.iter().rev().chain(&big).copied().collect();
    bridge.client.put("big", other.clone()).await.unwrap();
    let all = resume().send().await.unwrap();
    assert_eq!(all.status(), StatusCode::OK);
    assert!(all.bytes().await.unwrap() == other);
    let past = bridge.http.get(&url).header("Range", "bytes=99999999-");
    let past = past.send().await.unwrap();
    assert_eq!(past.status(), StatusCode::RANGE_NOT_SATISFIABLE);
}

#[tokio::test]
async fn webdav_deletes_folders_and_does_not_replace_a_folder_by_what_is_in_it() {
    let bridge = spawn_bounded_bridge().await;
    for name in ["ph/ph/a.jpg", "ph/ph/ph/b.jpg", "ph/other.jpg", "phone.txt"] {
        bridge
            .client
            .put(name, name.as_bytes().to_vec())
            .await
            .unwrap();
    }
    for from in ["ph/ph", "ph/other.jpg"] {
        let moved = bridge
            .http
            .request(method("MOVE"), format!("{}/{from}", bridge.dav))
            .header("Destination", format!("{}/ph", bridge.dav));
        let moved = moved.send().await.unwrap();
        assert_eq!(moved.status(), StatusCode::FORBIDDEN, "{from}");
    }
    assert!(bridge.client.head("ph/other.jpg").await.unwrap().is_some());

    let delete = |path: &'static str| {
        let request = bridge.http.delete(format!("{}/{path}", bridge.dav));
        async move { request.send().await.unwrap().status() }
    };
    assert_eq!(delete("ph/").await, StatusCode::NO_CONTENT);
    assert_eq!(delete("ph").await, StatusCode::NOT_FOUND);
    let left = bridge.client.list("", None, None).await.unwrap().names;
    assert_eq!(left, ["phone.txt"]);
}

/// A WebDAV bridge acts with one member's token and nothing else: it cannot
/// list, read, overwrite or delete another member's files, however the path
/// is spelled.
#[tokio::test]
async fn a_webdav_bridge_cannot_reach_another_members_files() {
    use lg_daemon::auth::{create_account, mint_user_token};

    let dir = tempdir().unwrap();
    init(dir.path()).unwrap();
    let config = EngineConfig {
        free_bytes_floor: 0,
        free_fraction_floor: 0.0,
        ..EngineConfig::default()
    };
    let (mut engine, _) = Engine::open(dir.path(), PlatformDurability, config).unwrap();
    let scopes = vec!["objects:read".to_string(), "objects:write".to_string()];
    let alice = create_account(&mut engine, "alice", "alice-password-123", "member", None).unwrap();
    let bob = create_account(&mut engine, "bob", "bob-password-1234", "member", None).unwrap();
    let alice_token = mint_user_token(&mut engine, &alice, "alice", scopes.clone())
        .unwrap()
        .secret;
    let bob_token = mint_user_token(&mut engine, &bob, "bob", scopes)
        .unwrap()
        .secret;
    let tokens = TokenStore::load(&engine).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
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
    tokio::spawn(async move {
        let _ = axum::serve(listener, router(state)).await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let alice_client = Client::with_token(format!("http://{addr}"), alice_token).unwrap();
    alice_client
        .put("docs/secret.txt", &b"alice's secret"[..])
        .await
        .unwrap();

    let bob_client = Client::with_token(format!("http://{addr}"), bob_token).unwrap();
    let vfs = Arc::new(VirtualFileSystem::new(bob_client));
    let mount = serve_webdav(vfs, "127.0.0.1:0".parse().unwrap(), false)
        .await
        .unwrap();
    let dav = format!("http://{}", mount.addr);
    let http = authenticated_http(&mount);

    for folder in ["/", "/docs/", &format!("/users/{}/docs/", alice.id)] {
        let propfind = http
            .request(method("PROPFIND"), format!("{dav}{folder}"))
            .header("Depth", "1")
            .send()
            .await
            .unwrap();
        let listing = propfind.text().await.unwrap();
        assert!(!listing.contains("secret.txt"), "{folder}: {listing}");
    }

    let alice_path = format!("/users/{}/docs/secret.txt", alice.id);
    for path in ["/docs/secret.txt", alice_path.as_str()] {
        let get = http.get(format!("{dav}{path}")).send().await.unwrap();
        assert_eq!(get.status(), StatusCode::NOT_FOUND, "GET {path}");
        let delete = http.delete(format!("{dav}{path}")).send().await.unwrap();
        assert_eq!(delete.status(), StatusCode::NOT_FOUND, "DELETE {path}");
        // A write lands in Bob's own library, never on Alice's file.
        let put = http
            .put(format!("{dav}{path}"))
            .body("bob's bytes")
            .send()
            .await
            .unwrap();
        assert_eq!(put.status(), StatusCode::CREATED, "PUT {path}");
    }

    assert_eq!(
        alice_client.get("docs/secret.txt").await.unwrap(),
        b"alice's secret"
    );
}
