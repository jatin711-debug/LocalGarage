//! Clients that read or write slowly, over real connections.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{mint_drop_token, TokenStore};
use lg_daemon::{AppState, DaemonConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};

/// More than any socket buffer on the way takes in.
const SIZE: usize = 24 * 1024 * 1024;

fn film() -> Vec<u8> {
    (0..SIZE as u32 / 4)
        .flat_map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes())
        .collect()
}

/// A daemon with the film in it, and the address of a Drop link.
async fn daemon() -> (tempfile::TempDir, SocketAddr, String) {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    let config = EngineConfig {
        free_bytes_floor: 0,
        free_fraction_floor: 0.0,
        ..EngineConfig::default()
    };
    let (mut engine, _) = Engine::open(tmp.path(), PlatformDurability, config).unwrap();
    engine.put("film", &film()[..]).unwrap();
    let drop = mint_drop_token(&mut engine, "party", "drops", 3600, None).unwrap();
    let bind = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let tokens = TokenStore::load(&engine).unwrap();
    let state = AppState::new(
        engine,
        tokens,
        DaemonConfig {
            bind,
            allow_anonymous: true,
            ..DaemonConfig::default()
        },
    );
    tokio::spawn(lg_daemon::serve(state));
    while TcpStream::connect(bind).await.is_err() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (tmp, bind, drop.id)
}

/// Ask for the film without reading the answer.
async fn ask(address: SocketAddr) -> TcpStream {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(16 * 1024).unwrap();
    let mut client = socket.connect(address).await.unwrap();
    client
        .write_all(b"GET /v1/objects/film HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    client
}

async fn rest(mut client: TcpStream) -> Vec<u8> {
    let mut answer = Vec::new();
    client.read_to_end(&mut answer).await.unwrap();
    let body = answer.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    assert!(answer.starts_with(b"HTTP/1.1 200"));
    answer.split_off(body)
}

/// Five hundred of these used to take 8 GB and every worker thread. Now the
/// ones that are not reading hold no chunk, so there is room for one that is.
#[tokio::test(flavor = "multi_thread")]
async fn clients_that_stop_reading_do_not_keep_others_from_downloading() {
    let (_tmp, address, _) = daemon().await;
    let mut stalled = Vec::new();
    for _ in 0..100 {
        stalled.push(ask(address).await);
    }
    // Let them fill what there is to fill.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let began = Instant::now();
    let film = film();
    assert!(rest(ask(address).await).await == film);
    let took = began.elapsed();
    assert!(took < Duration::from_secs(20), "{took:?}");

    // A paused one goes on where it was, and what it gets is right.
    for client in stalled.drain(..3) {
        assert!(rest(client).await == film);
    }
}

/// Anybody who has a Drop link can start uploads and never finish them. All
/// there were used to wait behind sixty-four of those.
#[tokio::test(flavor = "multi_thread")]
async fn a_drop_link_cannot_keep_others_from_uploading() {
    let (_tmp, address, link) = daemon().await;
    let start = |target: String| async move {
        let mut client = TcpStream::connect(address).await.unwrap();
        let request =
            format!("{target} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\n\r\nhello");
        client.write_all(request.as_bytes()).await.unwrap();
        client
    };
    let mut stalled = Vec::new();
    for i in 0..100 {
        stalled.push(start(format!("POST /drop/{link}/upload?name={i}")).await);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;

    let began = Instant::now();
    let mut upload = start("PUT /v1/objects/mine".to_string()).await;
    upload.write_all(b"world").await.unwrap();
    let mut answer = [0; 12];
    upload.read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"HTTP/1.1 201");
    assert!(began.elapsed() < Duration::from_secs(10));

    // A link that does not exist is told so at once.
    let mut unknown = start("POST /drop/nothing/upload?name=x".to_string()).await;
    unknown.read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"HTTP/1.1 404");
}
