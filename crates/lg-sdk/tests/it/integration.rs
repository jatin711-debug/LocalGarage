use std::net::SocketAddr;
use std::time::Duration;

use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{mint, TokenStore};
use lg_daemon::{router, AppState, DaemonConfig};
use lg_sdk::Client;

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

    // Give server a moment to accept
    tokio::time::sleep(Duration::from_millis(50)).await;
    (tmp, addr, secret)
}

#[tokio::test]
async fn sdk_put_get_head_delete_round_trip() {
    let (_tmp, addr, token) = spawn_test_server().await;
    let endpoint = format!("http://{addr}");
    let client = Client::with_token(&endpoint, &token).unwrap();

    // 1. Health check
    let health = client.health().await.unwrap();
    assert_eq!(health.status, "ok");

    // 2. Put object
    let payload = b"Hello from LocalGarage Rust SDK!";
    let meta = client.put("sdk/greeting.txt", &payload[..]).await.unwrap();
    assert_eq!(meta.name, "sdk/greeting.txt");
    assert_eq!(meta.size, payload.len() as u64);

    // 3. Head object
    let head = client.head("sdk/greeting.txt").await.unwrap().unwrap();
    assert_eq!(head.name, "sdk/greeting.txt");
    assert_eq!(head.size, payload.len() as u64);
    assert_eq!(head.content_hash, meta.content_hash);

    // 4. Get object
    let got = client.get("sdk/greeting.txt").await.unwrap();
    assert_eq!(got, payload);

    // 5. List objects
    let list = client.list("sdk/", None, None).await.unwrap();
    assert_eq!(list.names, vec!["sdk/greeting.txt"]);

    // 6. Delete object
    let deleted = client.delete("sdk/greeting.txt").await.unwrap();
    assert!(deleted);

    let head_after = client.head("sdk/greeting.txt").await.unwrap();
    assert!(head_after.is_none());
}

/// Longest one step of a watched test may take before it counts as stuck.
const STEP_LIMIT: Duration = Duration::from_secs(60);

/// Ends the test run, naming the step, when a test stops making progress.
///
/// This runs on its own thread and exits the process because a stuck runtime
/// can neither fire a timer nor be dropped, so a panic might never be reported.
struct Watchdog(std::sync::mpsc::Sender<&'static str>);

impl Watchdog {
    fn start(test: &'static str) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::Write;
            use std::sync::mpsc::RecvTimeoutError;

            let mut step = "starting";
            loop {
                match rx.recv_timeout(STEP_LIMIT) {
                    Ok(next) => step = next,
                    Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => {
                        // Written directly: the test harness holds back
                        // `eprintln!` until a test ends, and this one will not.
                        let _ = writeln!(
                            std::io::stderr(),
                            "\n{test} is stuck: \"{step}\" took over {STEP_LIMIT:?}"
                        );
                        std::process::exit(1);
                    }
                }
            }
        });
        Watchdog(tx)
    }

    fn step(&self, name: &'static str) {
        self.0.send(name).unwrap();
    }
}

/// Not a `#[tokio::test]`, so that the watchdog also covers shutting down.
#[test]
fn sdk_multipart_upload_session_workflow() {
    let watchdog = Watchdog::start("sdk_multipart_upload_session_workflow");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(multipart_upload_session_workflow(&watchdog));
    watchdog.step("shut down");
    drop(runtime);
}

async fn multipart_upload_session_workflow(watchdog: &Watchdog) {
    watchdog.step("start the server");
    let (_tmp, addr, token) = spawn_test_server().await;
    let endpoint = format!("http://{addr}");
    let client = Client::with_token(&endpoint, &token).unwrap();

    let chunk0 = vec![65u8; 100_000]; // 100KB of 'A'
    let chunk1 = vec![66u8; 150_000]; // 150KB of 'B'

    // 1. Create session
    watchdog.step("create the session");
    let session_id = client
        .create_upload_session("multipart_sdk.bin")
        .await
        .unwrap();

    // 2. Stage chunks
    watchdog.step("stage chunk 0");
    let c0 = client
        .stage_chunk(&session_id, 0, chunk0.clone())
        .await
        .unwrap();
    assert_eq!(c0.seq, 0);
    assert_eq!(c0.len, 100_000);

    watchdog.step("stage chunk 1");
    let c1 = client
        .stage_chunk(&session_id, 1, chunk1.clone())
        .await
        .unwrap();
    assert_eq!(c1.seq, 1);
    assert_eq!(c1.len, 150_000);

    // 3. Status check
    watchdog.step("read the session");
    let stat = client.get_session(&session_id).await.unwrap();
    assert_eq!(stat.bytes, 250_000);
    assert_eq!(stat.chunk_count, 2);

    // 4. Commit session
    watchdog.step("commit the session");
    let meta = client.commit_upload_session(&session_id).await.unwrap();
    assert_eq!(meta.name, "multipart_sdk.bin");
    assert_eq!(meta.size, 250_000);

    // 5. Download and verify
    watchdog.step("download the object");
    let mut expected = chunk0;
    expected.extend_from_slice(&chunk1);
    let downloaded = client.get("multipart_sdk.bin").await.unwrap();
    assert_eq!(downloaded, expected);

    // 6. Range read via SDK
    watchdog.step("download a range");
    let partial = client
        .get_range("multipart_sdk.bin", 99_995, Some(100_004))
        .await
        .unwrap();
    assert_eq!(partial.len(), 10);
    assert_eq!(&partial[0..5], &[65u8; 5]); // last 5 bytes of chunk 0
    assert_eq!(&partial[5..10], &[66u8; 5]); // first 5 bytes of chunk 1
}

#[tokio::test]
async fn sdk_get_range_inline_and_suffix() {
    let (_tmp, addr, token) = spawn_test_server().await;
    let endpoint = format!("http://{addr}");
    let client = Client::with_token(&endpoint, &token).unwrap();

    let data = b"0123456789abcdefghijklmnopqrstuvwxyz";
    client.put("alphabet.txt", &data[..]).await.unwrap();

    let slice1 = client.get_range("alphabet.txt", 0, Some(9)).await.unwrap();
    assert_eq!(slice1, b"0123456789");

    let slice2 = client.get_range("alphabet.txt", 10, None).await.unwrap();
    assert_eq!(slice2, b"abcdefghijklmnopqrstuvwxyz");
}

/// The way from a fresh node to a first token without stopping it: sign in
/// with the administrator's password and mint one.
#[tokio::test]
async fn a_signed_in_administrator_mints_and_revokes_tokens() {
    use lg_sdk::TokenKind;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    init(&root).unwrap();
    let (mut engine, _) = Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
    lg_daemon::auth::create_account(&mut engine, "root", "a-long-password", "admin", None).unwrap();
    let tokens = TokenStore::load(&engine).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let state = AppState::new(engine, tokens, DaemonConfig::default());
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });

    let anonymous = Client::new(&endpoint).unwrap();
    assert!(anonymous.sign_in("root", "wrong-password").await.is_err());
    let admin = anonymous.sign_in("root", "a-long-password").await.unwrap();
    let minted = admin
        .mint_token(TokenKind::Account, "laptop", Some("root"))
        .await
        .unwrap();
    assert_eq!(minted.info.username.as_deref(), Some("root"));
    let link = admin
        .create_drop_token("party", "drops/party", 3600, None)
        .await
        .unwrap();

    let laptop = Client::with_token(&endpoint, &minted.token).unwrap();
    laptop.put("hello.txt", &b"hi"[..]).await.unwrap();
    assert_eq!(laptop.list_tokens().await.unwrap().len(), 1);
    assert!(laptop.revoke_drop_token(&link.id).await.unwrap());
    assert!(!laptop.revoke_drop_token(&link.id).await.unwrap());

    assert!(admin.revoke_token(&minted.info.id).await.unwrap());
    assert!(laptop.list("", None, None).await.is_err());
    assert!(!admin.revoke_token("node:unknown").await.unwrap());

    let after = admin.clone();
    admin.sign_out().await.unwrap();
    assert!(after.list_tokens().await.is_err(), "the session has ended");
}
