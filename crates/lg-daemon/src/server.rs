//! Accepting connections, and stopping.
//!
//! Plain HTTP and HTTPS share one loop, so that both have the same limits: a
//! bounded number of connections, a deadline for sending a request, one for
//! reading a response, and one for finishing when the daemon is told to stop.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::time::{Instant, Sleep};
use tokio_rustls::TlsAcceptor;

/// Further connections wait in the operating system's queue.
const MAX_CONNECTIONS: usize = 1024;
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// For a complete request header, counted from the end of the request before.
const HEADER_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a client may leave data unread. Long, because a browser with a
/// paused video does exactly that, and a stalled download costs little.
const UNREAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How often a connection waiting for its client looks whether to give up.
const UNREAD_CHECK: Duration = Duration::from_secs(3);
/// What one HTTP/1 connection may have queued for a client, or one HTTP/2 stream.
const SEND_BUFFER: usize = 128 * 1024;
/// How long requests may take to finish once the daemon is stopping.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

/// Serve until `stop` completes, then let requests in progress finish for up to
/// `grace`. `stopping` is to be true by then: connections whose
/// client is not reading are not waited for.
pub async fn run(
    listener: TcpListener,
    tls: Option<TlsAcceptor>,
    app: axum::Router,
    stopping: Arc<AtomicBool>,
    stop: impl Future<Output = ()>,
    grace: Duration,
) {
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let graceful = GracefulShutdown::new();
    tokio::pin!(stop);

    loop {
        // A free slot first: a connection accepted without one could only sit
        // there, while the operating system thinks it is being served.
        let accepted = async {
            let slot = connections.clone().acquire_owned().await;
            (slot, listener.accept().await)
        };
        let (slot, accepted) = tokio::select! {
            accepted = accepted => accepted,
            _ = &mut stop => break,
        };
        let (slot, stream) = match (slot, accepted) {
            (Ok(slot), Ok((stream, _))) => (slot, stream),
            (Err(_), _) => break,
            (_, Err(error)) => {
                // Usually out of file descriptors. Trying again at once would
                // spin until one is free.
                tracing::warn!(%error, "could not accept a connection");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let (tls, app, watcher) = (tls.clone(), app.clone(), graceful.watcher());
        let stream = Unread::new(stream, stopping.clone());
        tokio::spawn(async move {
            let _slot = slot;
            let Some(tls) = tls else {
                return serve(stream, app, watcher).await;
            };
            match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, tls.accept(stream)).await {
                Ok(Ok(stream)) => serve(stream, app, watcher).await,
                Ok(Err(error)) => tracing::debug!(%error, "TLS handshake failed"),
                Err(_) => tracing::debug!("TLS handshake timed out"),
            }
        });
    }

    // Refuse new connections from here on instead of leaving them waiting.
    drop(listener);
    if tokio::time::timeout(grace, graceful.shutdown())
        .await
        .is_err()
    {
        tracing::warn!(
            seconds = grace.as_secs(),
            "stopping with requests still in progress"
        );
    }
}

async fn serve<S>(stream: S, app: axum::Router, watcher: hyper_util::server::graceful::Watcher)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut builder = Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .max_buf_size(SEND_BUFFER);
    builder
        .http2()
        .timer(TokioTimer::new())
        .adaptive_window(true)
        .max_send_buf_size(SEND_BUFFER)
        .keep_alive_interval(Some(Duration::from_secs(30)))
        .keep_alive_timeout(Duration::from_secs(20));
    let service = TowerToHyperService::new(app);
    let connection = builder.serve_connection_with_upgrades(TokioIo::new(stream), service);
    if let Err(error) = watcher.watch(connection).await {
        tracing::debug!(%error, "connection ended");
    }
}

/// Completes when the process is asked to stop: ctrl-c, or the signal a service
/// manager sends.
pub async fn stop_requested() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(error) => {
                tracing::warn!(%error, "cannot handle SIGTERM");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows;
        let signals = (
            windows::ctrl_break(),
            windows::ctrl_close(),
            windows::ctrl_shutdown(),
        );
        if let (Ok(mut stop), Ok(mut close), Ok(mut shutdown)) = signals {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = stop.recv() => {}
                _ = close.recv() => {}
                _ = shutdown.recv() => {}
            }
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// A connection that fails once the peer has left what it was sent unread for
/// [`UNREAD_TIMEOUT`]. Otherwise a client that opens its window to zero and
/// keeps the connection alive holds its slot for good.
struct Unread<S> {
    stream: S,
    stopping: Arc<AtomicBool>,
    /// Set while a write is waiting for the peer: since when, and the next time
    /// to look.
    waiting: Option<(Instant, Pin<Box<Sleep>>)>,
}

impl<S> Unread<S> {
    fn new(stream: S, stopping: Arc<AtomicBool>) -> Self {
        Unread {
            stream,
            stopping,
            waiting: None,
        }
    }

    fn check<T>(&mut self, cx: &mut Context<'_>, poll: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        if poll.is_ready() {
            self.waiting = None;
            return poll;
        }
        let (since, check) = self
            .waiting
            .get_or_insert_with(|| (Instant::now(), Box::pin(tokio::time::sleep(UNREAD_CHECK))));
        while check.as_mut().poll(cx).is_ready() {
            if since.elapsed() >= UNREAD_TIMEOUT || self.stopping.load(Ordering::Relaxed) {
                return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
            }
            check.as_mut().reset(Instant::now() + UNREAD_CHECK);
        }
        Poll::Pending
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Unread<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Unread<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.check(cx, poll)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.check(cx, poll)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let poll = Pin::new(&mut self.stream).poll_flush(cx);
        self.check(cx, poll)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let poll = Pin::new(&mut self.stream).poll_shutdown(cx);
        self.check(cx, poll)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test(start_paused = true)]
    async fn a_peer_that_stops_reading_is_dropped_and_a_slow_one_is_not() {
        let (near, mut far) = tokio::io::duplex(16);
        let mut near = Unread::new(near, Arc::default());
        let writing = tokio::spawn(async move {
            let mut written = 0;
            loop {
                match near.write(&[7; 16]).await {
                    Ok(n) => written += n,
                    Err(error) => return (written, error.kind()),
                }
            }
        });
        // Each pause is within the limit, together they are far beyond it.
        let mut buf = [0; 16];
        for _ in 0..8 {
            tokio::time::sleep(UNREAD_TIMEOUT - UNREAD_CHECK).await;
            far.read_exact(&mut buf).await.unwrap();
        }
        let (written, error) = writing.await.unwrap();
        assert_eq!(written, 16 * 9);
        assert_eq!(error, io::ErrorKind::TimedOut);
    }

    /// Ask for something far larger than any buffer on the way.
    fn endless() -> axum::Router {
        let body = || async {
            let pieces = std::iter::repeat_with(|| Ok::<_, io::Error>(vec![0u8; 64 * 1024]));
            axum::body::Body::from_stream(tokio_stream::iter(pieces))
        };
        axum::Router::new().route("/", axum::routing::get(body))
    }

    async fn stopping_takes(read_on: bool, grace: Duration) -> Duration {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let stopping = Arc::new(AtomicBool::new(false));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let stop_signal = async {
            let _ = stopped.await;
        };
        let app = endless();
        let server = tokio::spawn(run(
            listener,
            None,
            app,
            stopping.clone(),
            stop_signal,
            grace,
        ));
        let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut start = [0; 12];
        client.read_exact(&mut start).await.unwrap();
        assert_eq!(&start, b"HTTP/1.1 200");

        stopping.store(true, Ordering::Relaxed);
        stop.send(()).unwrap();
        let began = Instant::now();
        let reader = tokio::spawn(async move {
            let mut buf = vec![0; 1 << 20];
            while read_on && client.read(&mut buf).await.is_ok_and(|n| n > 0) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            client
        });
        server.await.unwrap();
        reader.abort();
        began.elapsed()
    }

    #[tokio::test]
    async fn stopping_waits_for_a_client_that_is_but_not_forever() {
        let grace = UNREAD_CHECK * 2;
        let took = stopping_takes(true, grace).await;
        assert!(took >= grace && took < grace * 2, "{took:?}");
    }

    /// `systemctl stop` must not hang on one client, whatever it does.
    #[tokio::test]
    async fn stopping_does_not_wait_for_a_client_that_is_not_reading() {
        let took = stopping_takes(false, SHUTDOWN_TIMEOUT).await;
        assert!(took < UNREAD_CHECK * 3, "{took:?}");
    }
}
