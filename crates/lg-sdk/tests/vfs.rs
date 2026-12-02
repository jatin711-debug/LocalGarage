use std::net::SocketAddr;
use std::time::Duration;

use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{mint, TokenStore};
use lg_daemon::{router, AppState, DaemonConfig};
use lg_sdk::{Client, VirtualFileSystem};

async fn spawn_test_server() -> (tempfile::TempDir, SocketAddr, String) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    init(&root).unwrap();

    let secret = {
        let (mut engine, _) =
            Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
        mint(&mut engine, "primary").unwrap().secret
    };

    let (engine, _) = Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
    let tokens = TokenStore::load(&engine).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let config = DaemonConfig {
        bind: addr,
        scrub_interval: None,
        gc_interval: None,
        session_sweep_interval: None,
        ..DaemonConfig::default()
    };
    let state = AppState::new(engine, tokens, config);

    tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    (tmp, addr, secret)
}

#[tokio::test]
async fn test_virtual_filesystem_tree_and_operations() {
    let (_tmp, addr, token) = spawn_test_server().await;
    let endpoint = format!("http://{addr}");

    let client = Client::with_token(&endpoint, &token).unwrap();
    let vfs = VirtualFileSystem::new(client);

    // 1. Write hierarchical files through VFS
    vfs.write(
        "docs/reports/annual_2026.txt",
        b"Annual Report 2026 content",
    )
    .await
    .unwrap();
    vfs.write("docs/notes.md", b"# Markdown notes")
        .await
        .unwrap();
    vfs.write("images/banner.png", b"PNG-DATA-BYTES")
        .await
        .unwrap();

    // 2. Readdir root
    let root_entries = vfs.readdir("/").await.unwrap();
    let root_names: Vec<&str> = root_entries.iter().map(|n| n.name()).collect();
    assert!(root_names.contains(&"docs"));
    assert!(root_names.contains(&"images"));

    // 3. Readdir docs
    let docs_entries = vfs.readdir("docs").await.unwrap();
    let docs_names: Vec<&str> = docs_entries.iter().map(|n| n.name()).collect();
    assert!(docs_names.contains(&"reports"));
    assert!(docs_names.contains(&"notes.md"));

    // 4. Lookup file and check metadata
    let node = vfs
        .lookup("docs/notes.md")
        .await
        .unwrap()
        .expect("file should exist");
    assert!(node.is_file());
    assert_eq!(node.size(), b"# Markdown notes".len() as u64);

    // 5. Streaming range read (VFS HTTP 206 range request)
    let range_bytes = vfs.read("docs/notes.md", 2, 8).await.unwrap();
    assert_eq!(&range_bytes[..], b"Markdown");

    // 6. Read all
    let all_bytes = vfs.read_all("images/banner.png").await.unwrap();
    assert_eq!(&all_bytes[..], b"PNG-DATA-BYTES");

    // 7. Delete file
    let deleted = vfs.remove("docs/notes.md").await.unwrap();
    assert!(deleted);
    let after_delete = vfs.lookup("docs/notes.md").await.unwrap();
    assert!(after_delete.is_none());
}

/// Serve a node pre-seeded with `count` objects written straight through the
/// engine, so the test exercises the listing rather than upload speed.
async fn spawn_seeded_server(count: usize) -> (tempfile::TempDir, SocketAddr, String) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    init(&root).unwrap();
    let (mut engine, _) = Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
    let secret = mint(&mut engine, "primary").unwrap().secret;
    for index in 0..count {
        let name = format!("bulk/dir{}/file{index:05}.txt", index % 3);
        engine
            .put(&name, std::io::Cursor::new(format!("body {index}")))
            .unwrap();
    }
    let tokens = TokenStore::load(&engine).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = DaemonConfig {
        bind: addr,
        scrub_interval: None,
        gc_interval: None,
        session_sweep_interval: None,
        ..DaemonConfig::default()
    };
    let state = AppState::new(engine, tokens, config);
    tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    (tmp, addr, secret)
}

fn requests_total(metrics: &str) -> u64 {
    metrics
        .lines()
        .find(|line| line.starts_with("lg_requests_total"))
        .and_then(|line| line.split_whitespace().last())
        .and_then(|value| value.parse().ok())
        .expect("lg_requests_total metric")
}

#[tokio::test]
async fn refresh_follows_cursor_and_uses_listing_metadata() {
    const COUNT: usize = 1_001;
    let (_tmp, addr, token) = spawn_seeded_server(COUNT).await;
    let client = Client::with_token(format!("http://{addr}"), &token).unwrap();
    let vfs = VirtualFileSystem::new(client.clone());

    let before = requests_total(&client.metrics().await.unwrap());
    vfs.refresh().await.unwrap();
    let after = requests_total(&client.metrics().await.unwrap());
    // Two LIST pages (1000 + 1); no per-object HEAD requests.
    assert!(
        after - before <= 4,
        "refresh issued {} requests",
        after - before
    );

    let mut files = 0;
    for dir in ["bulk/dir0", "bulk/dir1", "bulk/dir2"] {
        let entries = vfs.readdir(dir).await.unwrap();
        assert!(entries.iter().all(|node| node.is_file()));
        files += entries.len();
    }
    assert_eq!(files, COUNT, "every object past the first page is listed");

    let last = vfs
        .lookup("bulk/dir1/file01000.txt")
        .await
        .unwrap()
        .expect("object from the second page");
    assert_eq!(last.size(), "body 1000".len() as u64);

    // A fresh listing is reused instead of re-walking every page.
    let before = requests_total(&client.metrics().await.unwrap());
    vfs.refresh_if_stale(Duration::from_secs(60)).await.unwrap();
    let after = requests_total(&client.metrics().await.unwrap());
    assert_eq!(after - before, 1, "only the metrics request itself");

    // Writes and deletes update the cached tree without a full re-list.
    let before = requests_total(&client.metrics().await.unwrap());
    vfs.write("bulk/dir3/new.txt", b"new").await.unwrap();
    assert!(vfs.lookup("bulk/dir3/new.txt").await.unwrap().is_some());
    let root: Vec<String> = vfs
        .readdir("bulk")
        .await
        .unwrap()
        .iter()
        .map(|node| node.name().to_string())
        .collect();
    assert_eq!(root, vec!["dir0", "dir1", "dir2", "dir3"]);
    assert!(vfs.remove("bulk/dir3/new.txt").await.unwrap());
    let after = requests_total(&client.metrics().await.unwrap());
    assert_eq!(after - before, 3, "PUT + DELETE + the metrics request");
    let root: Vec<String> = vfs
        .readdir("bulk")
        .await
        .unwrap()
        .iter()
        .map(|node| node.name().to_string())
        .collect();
    assert_eq!(root, vec!["dir0", "dir1", "dir2"]);
}
