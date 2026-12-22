//! Object names and upload/download framing against a real in-process daemon.

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::stream;
use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{create_account, mint, mint_user_token, TokenStore};
use lg_daemon::{router, AppState, DaemonConfig};
use lg_sdk::{Bytes, Client, Error};

struct Server {
    _tmp: tempfile::TempDir,
    addr: SocketAddr,
    admin: String,
    bounded: String,
}

async fn spawn_server() -> Server {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    init(&root).unwrap();
    let config = EngineConfig {
        free_bytes_floor: 0,
        free_fraction_floor: 0.0,
        ..EngineConfig::default()
    };
    let (mut engine, _) = Engine::open(&root, PlatformDurability, config).unwrap();
    let admin = mint(&mut engine, "primary").unwrap().secret;
    let account = create_account(
        &mut engine,
        "bounded",
        "bounded-password-123",
        "member",
        Some(1 << 20),
    )
    .unwrap();
    let scopes = vec!["objects:read".to_string(), "objects:write".to_string()];
    let bounded = mint_user_token(&mut engine, &account, "bounded", scopes)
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
        axum::serve(listener, router(state)).await.unwrap();
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    Server {
        _tmp: tmp,
        addr,
        admin,
        bounded,
    }
}

const SPECIAL_NAMES: &[&str] = &[
    "report#2",
    "a?b=c",
    "100%",
    "sp ace",
    "plus+sign",
    "ünï/cødé",
    "dir/sub/file",
    "q&a=1;x",
];

fn payload_for(name: &str) -> Vec<u8> {
    format!("payload of <{name}>").into_bytes()
}

#[tokio::test]
async fn special_object_names_round_trip_exactly() {
    let server = spawn_server().await;
    let client = Client::with_token(format!("http://{}", server.addr), &server.admin).unwrap();

    let original = client.put("report", &b"original report"[..]).await.unwrap();

    for name in SPECIAL_NAMES {
        let payload = payload_for(name);
        let meta = client.put(name, payload.clone()).await.unwrap();
        assert_eq!(meta.name, *name, "PUT stored the wrong name");
        assert_eq!(meta.size, payload.len() as u64);

        assert_eq!(client.get(name).await.unwrap(), payload, "GET {name:?}");
        let head = client.head(name).await.unwrap().expect("HEAD finds object");
        assert_eq!(head.size, payload.len() as u64);
        assert_eq!(head.content_hash, meta.content_hash);

        // The prefix travels in the query string and must survive intact.
        let listed = client.list(name, None, None).await.unwrap();
        assert_eq!(listed.names, vec![name.to_string()], "LIST prefix {name:?}");
    }

    // `report#2` must never have been sent as `report`.
    assert_eq!(client.get("report").await.unwrap(), b"original report");
    let report = client.head("report").await.unwrap().unwrap();
    assert_eq!(report.version, original.version);
    assert_eq!(report.content_hash, original.content_hash);

    // Walking the listing one entry at a time sends every name back as the
    // `after` cursor; the walk must visit each stored name exactly once.
    let mut walked = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = client.list("", after.as_deref(), Some(1)).await.unwrap();
        walked.extend(page.names);
        match page.next_after {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    let mut expected: Vec<String> = SPECIAL_NAMES.iter().map(|n| n.to_string()).collect();
    expected.push("report".to_string());
    expected.sort();
    assert_eq!(walked, expected);

    for name in SPECIAL_NAMES {
        assert!(client.delete(name).await.unwrap(), "DELETE {name:?}");
        assert!(client.head(name).await.unwrap().is_none());
    }
    assert_eq!(client.get("report").await.unwrap(), b"original report");
}

#[tokio::test]
async fn names_a_url_cannot_carry_are_rejected_locally() {
    let server = spawn_server().await;
    let client = Client::with_token(format!("http://{}", server.addr), &server.admin).unwrap();
    client.put("a/b", &b"b"[..]).await.unwrap();

    for name in ["", "a/./b", "a/../b", ".."] {
        let error = client.put(name, &b"x"[..]).await.unwrap_err();
        assert!(
            matches!(error, Error::InvalidName { .. }),
            "{name:?}: {error}"
        );
    }
    // `a/./b` would otherwise have been collapsed onto `a/b`.
    assert_eq!(client.get("a/b").await.unwrap(), b"b");
    assert!(matches!(
        client.get("a/./b").await.unwrap_err(),
        Error::InvalidName { .. }
    ));
}

fn chunked(parts: &[&'static [u8]]) -> impl futures_util::Stream<Item = std::io::Result<Bytes>> {
    let items: Vec<std::io::Result<Bytes>> = parts
        .iter()
        .map(|part| Ok(Bytes::from_static(part)))
        .collect();
    stream::iter(items)
}

#[tokio::test]
async fn sized_stream_uploads_work_for_bounded_accounts() {
    let server = spawn_server().await;
    let client = Client::with_token(format!("http://{}", server.addr), &server.bounded).unwrap();

    // Without a declared length the daemon cannot admit the upload against
    // the account quota.
    let chunked_upload = client
        .put_stream("bounded/unsized.bin", chunked(&[b"abc", b"def"]), None)
        .await;
    assert!(
        chunked_upload.is_err(),
        "chunked upload to a bounded account"
    );

    let meta = client
        .put_stream_sized(
            "bounded/sized#1.bin",
            chunked(&[b"abc", b"def", b"ghi"]),
            9,
            None,
        )
        .await
        .unwrap();
    assert_eq!(meta.name, "bounded/sized#1.bin");
    assert_eq!(meta.size, 9);
    assert_eq!(
        client.get("bounded/sized#1.bin").await.unwrap(),
        b"abcdefghi"
    );

    // An empty buffered PUT must still declare `Content-Length: 0`.
    let empty = client.put("bounded/empty", Bytes::new()).await.unwrap();
    assert_eq!(empty.size, 0);
    assert!(client.get("bounded/empty").await.unwrap().is_empty());
}

#[tokio::test]
async fn sized_stream_uploads_never_commit_a_length_mismatch() {
    let server = spawn_server().await;
    let client = Client::with_token(format!("http://{}", server.addr), &server.admin).unwrap();

    let short = client
        .put_stream_sized("mismatch/short", chunked(&[b"abc"]), 10, None)
        .await;
    assert!(short.is_err(), "short stream must fail");
    assert!(client.head("mismatch/short").await.unwrap().is_none());

    let long = client
        .put_stream_sized("mismatch/long", chunked(&[b"abc", b"defgh"]), 4, None)
        .await;
    assert!(long.is_err(), "overlong stream must fail");
    assert!(client.head("mismatch/long").await.unwrap().is_none());
}

#[tokio::test]
async fn object_stream_download_verifies_length_and_exposes_hash() {
    let server = spawn_server().await;
    let client = Client::with_token(format!("http://{}", server.addr), &server.admin).unwrap();

    let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let meta = client.put("big/stream.bin", payload.clone()).await.unwrap();

    let mut download = client.get_object_stream("big/stream.bin").await.unwrap();
    assert_eq!(download.content_length(), Some(payload.len() as u64));
    assert_eq!(download.content_hash(), Some(meta.content_hash.as_str()));
    let mut received = Vec::new();
    while let Some(chunk) = download.chunk().await.unwrap() {
        received.extend_from_slice(&chunk);
    }
    assert_eq!(download.received(), payload.len() as u64);
    assert_eq!(received, payload);

    assert!(matches!(
        client
            .get_object_stream("big/missing.bin")
            .await
            .unwrap_err(),
        Error::NotFound { .. }
    ));
}
