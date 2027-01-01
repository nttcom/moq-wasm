use std::{
    collections::HashMap,
    convert::Infallible,
    error::Error,
    future::Future,
    io::{self, ErrorKind},
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    HeaderMap, Request, Response, StatusCode,
    body::{Body, Bytes, Incoming},
    header::{
        ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
        AUTHORIZATION, CONTENT_TYPE, HeaderValue,
    },
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
    sync::watch,
    task::JoinHandle,
};

#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub type JsonResponse = Response<Full<Bytes>>;

/// Above the load balancer's 600 s keep-alive so idle connections survive until
/// it closes them.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(620);

/// The wait after a failed accept. With no file descriptor left the connection
/// stays in the backlog, so the next accept fails at once.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// How long a drain waits for the requests in progress. Cloud Run kills the
/// process 10 s after `SIGTERM` and telemetry still has to flush in that time.
pub const DRAIN_LIMIT: Duration = Duration::from_secs(8);

/// Accepts connections on a listener and serves each over HTTP/1 on its own
/// task. Dropping it stops accepting; connections already open run to their end
/// if the runtime lives that long. `drain` waits for them.
pub struct HttpServer {
    accept_handle: JoinHandle<()>,
    drain_sender: watch::Sender<()>,
}

impl HttpServer {
    pub fn run<H, F, B>(listener: TcpListener, handler: H) -> Self
    where
        H: Fn(Request<Incoming>, SocketAddr) -> F + Send + Sync + 'static,
        F: Future<Output = Response<B>> + Send + 'static,
        B: Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn Error + Send + Sync>>,
    {
        let handler = Arc::new(handler);
        let (drain_sender, drain_receiver) = watch::channel(());
        let accept_handle = tokio::spawn(async move {
            loop {
                let (stream, peer) = accept_next(|| listener.accept()).await;
                let handler = Arc::clone(&handler);
                tokio::spawn(serve_connection(
                    stream,
                    handler,
                    peer,
                    drain_receiver.clone(),
                ));
            }
        });
        Self {
            accept_handle,
            drain_sender,
        }
    }

    /// Stops accepting, closes idle connections, and waits up to `DRAIN_LIMIT`
    /// for the others to finish their current request. A request still running
    /// then is cut, so no handler runs once this returns. A connection still in
    /// the listen backlog is reset unanswered.
    pub async fn drain(mut self) {
        self.accept_handle.abort();
        // Until it has ended, the accept loop may still spawn a connection.
        let _ = (&mut self.accept_handle).await;
        self.drain_sender.send_replace(());
        self.drain_sender.closed().await;
    }
}

async fn accept_next<T, F>(mut accept: impl FnMut() -> F) -> T
where
    F: Future<Output = io::Result<T>>,
{
    loop {
        match accept().await {
            Ok(accepted) => return accepted,
            Err(error) => {
                tracing::warn!(%error, "accept failed");
                let one_connection_only = matches!(
                    error.kind(),
                    ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
                );
                if !one_connection_only {
                    tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                }
            }
        }
    }
}

/// Holds `drain_receiver` until the connection and its handler are dropped,
/// which is what `HttpServer::drain` waits for.
async fn serve_connection<S, H, F, B>(
    stream: S,
    handler: Arc<H>,
    peer: SocketAddr,
    mut drain_receiver: watch::Receiver<()>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    H: Fn(Request<Incoming>, SocketAddr) -> F + Send + Sync + 'static,
    F: Future<Output = Response<B>> + Send + 'static,
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let service = service_fn(move |request| {
        let response = handler(request, peer);
        async move { Ok::<_, Infallible>(response.await) }
    });
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_READ_TIMEOUT)
        .serve_connection(TokioIo::new(stream), service);
    tokio::pin!(connection);
    let closed = tokio::select! {
        // First, so that a request this connection has already received is answered.
        biased;
        closed = connection.as_mut() => closed,
        // An error means `HttpServer` was dropped, which leaves connections alone.
        Ok(()) = drain_receiver.changed() => {
            connection.as_mut().graceful_shutdown();
            let Ok(closed) = tokio::time::timeout(DRAIN_LIMIT, connection).await else {
                tracing::warn!(remote_address = %peer, "request cut by the shutdown");
                return;
            };
            closed
        }
    };
    if let Err(error) = closed {
        tracing::debug!(%peer, %error, "connection closed with error");
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.accept_handle.abort();
    }
}

/// A body that does not serialize is sent as `null`.
pub fn json_response(status: StatusCode, body: &impl Serialize) -> JsonResponse {
    let body = serde_json::to_vec(body).unwrap_or_else(|_| b"null".to_vec());
    raw_json_response(status, Bytes::from(body))
}

pub fn raw_json_response(status: StatusCode, body: Bytes) -> JsonResponse {
    let mut response = Response::new(Full::new(body));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

pub fn healthz_response() -> JsonResponse {
    json_response(StatusCode::OK, &json!({ "status": "ok" }))
}

pub fn error_response(status: StatusCode, error: &str) -> JsonResponse {
    json_response(status, &json!({ "error": error }))
}

pub fn empty_response(status: StatusCode) -> JsonResponse {
    let mut response = Response::new(Full::default());
    *response.status_mut() = status;
    response
}

/// Waits for `SIGINT` (Ctrl-C) or, on Unix, `SIGTERM`. As PID 1 in a container
/// the process has no default `SIGTERM` action, so `docker stop` and Cloud Run
/// would otherwise wait for `SIGKILL` and drop buffered telemetry.
pub async fn shutdown_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => {}
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

/// The key of a per-client limit: the client's IPv4 address, or the /64 of its
/// IPv6 address, which one client usually holds. An IPv4-mapped address counts
/// as its IPv4 one.
///
/// `trusted_proxy_hops` proxies in front of the server append to
/// `X-Forwarded-For`; the client address is the entry `trusted_proxy_hops` from
/// the end across all `X-Forwarded-For` header lines, or `peer` when
/// `trusted_proxy_hops == 0`, there are too few entries, or the entry is not an
/// IP address.
pub fn client_key(headers: &HeaderMap, peer: IpAddr, trusted_proxy_hops: usize) -> IpAddr {
    let entries: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .collect();
    let client: IpAddr = entries
        .len()
        .checked_sub(trusted_proxy_hops)
        .and_then(|index| entries.get(index)?.parse().ok())
        .unwrap_or(peer);
    match client.to_canonical() {
        IpAddr::V4(address) => IpAddr::V4(address),
        IpAddr::V6(address) => {
            IpAddr::V6(Ipv6Addr::from_bits(address.to_bits() & (u128::MAX << 64)))
        }
    }
}

/// `methods` and `headers` are comma-separated lists; panics if either is not
/// a valid header value.
pub fn allow_any_origin<B>(
    mut response: Response<B>,
    methods: &'static str,
    headers: &'static str,
) -> Response<B> {
    let response_headers = response.headers_mut();
    response_headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    response_headers.insert(
        ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(methods),
    );
    response_headers.insert(
        ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(headers),
    );
    response
}

/// A name given twice keeps its last value.
pub fn query_params(query: Option<&str>) -> HashMap<String, String> {
    url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}

/// `None` when the `Authorization` header is absent, is not UTF-8, is not
/// `Bearer`, or has an empty token.
pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .filter(|token| !token.is_empty())
}

pub const MAX_JSON_BODY_BYTES: usize = 16 * 1024;

/// `None` when the body is longer than `MAX_JSON_BODY_BYTES`, fails to read,
/// or is not JSON of `T`.
pub async fn read_json<T, B>(body: B) -> Option<T>
where
    T: DeserializeOwned,
    B: Body,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    read_json_within(body, MAX_JSON_BODY_BYTES).await
}

/// `read_json` for a route whose body may be up to `max_bytes` long.
pub async fn read_json_within<T, B>(body: B, max_bytes: usize) -> Option<T>
where
    T: DeserializeOwned,
    B: Body,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let bytes = Limited::new(body, max_bytes)
        .collect()
        .await
        .ok()?
        .to_bytes();
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        future::Future,
        pin::Pin,
        task::{Context, Poll},
        time::Duration,
    };

    use http_body_util::BodyExt;
    use hyper::body::Frame;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
        net::TcpStream,
        sync::{Notify, oneshot},
        time::{Instant, Sleep},
    };

    use super::*;

    async fn body_of(response: Response<Full<Bytes>>) -> Bytes {
        response.into_body().collect().await.unwrap().to_bytes()
    }

    fn start_connection<H, F, B>(handler: H) -> (DuplexStream, JoinHandle<()>)
    where
        H: Fn(Request<Incoming>, SocketAddr) -> F + Send + Sync + 'static,
        F: Future<Output = Response<B>> + Send + 'static,
        B: Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn Error + Send + Sync>>,
    {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let peer = "127.0.0.1:0".parse().unwrap();
        let (_, drain_receiver) = watch::channel(());
        let task = tokio::spawn(serve_connection(
            server,
            Arc::new(handler),
            peer,
            drain_receiver,
        ));
        (client, task)
    }

    async fn read_response<S>(stream: &mut S) -> String
    where
        S: AsyncRead + Unpin,
    {
        let mut response = Vec::new();
        let header_end = loop {
            let mut chunk = [0u8; 1024];
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "connection closed before response headers");
            response.extend_from_slice(&chunk[..read]);
            if let Some(index) = response.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let headers = String::from_utf8_lossy(&response[..header_end]).to_ascii_lowercase();
        let content_length = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .map(|value| value.trim().parse::<usize>().unwrap())
            .unwrap_or(0);
        while response.len() < header_end + content_length {
            let mut chunk = [0u8; 1024];
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "connection closed before response body");
            response.extend_from_slice(&chunk[..read]);
        }
        String::from_utf8_lossy(&response).into_owned()
    }

    async fn read_until<S>(stream: &mut S, needle: &[u8]) -> Vec<u8>
    where
        S: AsyncRead + Unpin,
    {
        let mut read = Vec::new();
        while !read.windows(needle.len()).any(|window| window == needle) {
            let mut chunk = [0u8; 1024];
            let count = stream.read(&mut chunk).await.unwrap();
            assert!(count > 0, "connection closed before {needle:?}");
            read.extend_from_slice(&chunk[..count]);
        }
        read
    }

    struct DelayedBody {
        sleep: Pin<Box<Sleep>>,
        sent_first: bool,
        sent_second: bool,
    }

    impl DelayedBody {
        fn after(delay: Duration) -> Self {
            Self {
                sleep: Box::pin(tokio::time::sleep(delay)),
                sent_first: false,
                sent_second: false,
            }
        }
    }

    impl Body for DelayedBody {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            if !self.sent_first {
                self.sent_first = true;
                return Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"first")))));
            }
            if !self.sent_second {
                if self.sleep.as_mut().poll(cx).is_pending() {
                    return Poll::Pending;
                }
                self.sent_second = true;
                return Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"second")))));
            }
            Poll::Ready(None)
        }
    }

    #[tokio::test]
    async fn a_connection_with_an_incomplete_header_is_closed_after_620_seconds() {
        // Arrange
        tokio::time::pause();
        let (mut client, _connection) = start_connection(
            |_request: Request<Incoming>, _peer: SocketAddr| async move { healthz_response() },
        );
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: test\r\n")
            .await
            .unwrap();
        tokio::task::yield_now().await;

        // Act
        let mut answer = Vec::new();
        let read = tokio::time::timeout(
            HEADER_READ_TIMEOUT + Duration::from_secs(1),
            client.read_to_end(&mut answer),
        );
        tokio::pin!(read);
        tokio::time::advance(HEADER_READ_TIMEOUT).await;
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(1)).await;

        // Assert
        assert_eq!(
            read.await
                .expect("connection still open after 620 s")
                .unwrap(),
            0
        );
        assert!(answer.is_empty());
    }

    #[tokio::test]
    async fn an_idle_keep_alive_connection_serves_a_request_after_601_seconds() {
        // Arrange
        tokio::time::pause();
        let (mut client, _connection) = start_connection(
            |_request: Request<Incoming>, _peer: SocketAddr| async move { healthz_response() },
        );
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: test\r\n\r\n")
            .await
            .unwrap();
        let first = read_response(&mut client).await;
        assert!(first.starts_with("HTTP/1.1 200 OK\r\n"), "{first}");
        tokio::task::yield_now().await;

        // Act
        tokio::time::advance(Duration::from_secs(601)).await;
        tokio::task::yield_now().await;
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut second = String::new();
        client.read_to_string(&mut second).await.unwrap();

        // Assert
        assert!(second.starts_with("HTTP/1.1 200 OK\r\n"), "{second}");
        assert!(second.ends_with(r#"{"status":"ok"}"#), "{second}");
    }

    #[tokio::test]
    async fn a_response_streaming_longer_than_620_seconds_is_not_cut() {
        // Arrange
        tokio::time::pause();
        let (mut client, _connection) = start_connection(
            |_request: Request<Incoming>, _peer: SocketAddr| async move {
                Response::new(DelayedBody::after(
                    HEADER_READ_TIMEOUT + Duration::from_secs(1),
                ))
            },
        );
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut answer = read_until(&mut client, b"first").await;

        // Act
        tokio::time::advance(HEADER_READ_TIMEOUT + Duration::from_secs(1)).await;
        let mut rest = String::new();
        client.read_to_string(&mut rest).await.unwrap();
        answer.extend_from_slice(rest.as_bytes());
        let answer = String::from_utf8_lossy(&answer);

        // Assert
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        assert!(answer.contains("5\r\nfirst\r\n"), "{answer}");
        assert!(answer.contains("6\r\nsecond\r\n"), "{answer}");
        assert!(answer.ends_with("0\r\n\r\n"), "{answer}");
    }

    async fn time_to_accept_after(failures: Vec<io::Error>) -> Duration {
        tokio::time::pause();
        let started = Instant::now();
        let mut results = failures.into_iter().map(Err).chain([Ok(())]);
        accept_next(|| std::future::ready(results.next().unwrap())).await;
        started.elapsed()
    }

    #[tokio::test]
    async fn an_accept_that_keeps_failing_is_retried_after_a_wait_each_time() {
        // Arrange
        let no_descriptors = (0..3).map(|_| io::Error::other("too many open files"));

        // Act
        let waited = time_to_accept_after(no_descriptors.collect()).await;

        // Assert: the timer rounds each wait up to the next millisecond
        assert!(waited >= ACCEPT_RETRY_DELAY * 3, "{waited:?}");
        assert!(waited < ACCEPT_RETRY_DELAY * 4, "{waited:?}");
    }

    #[tokio::test]
    async fn an_accept_after_a_connection_that_failed_alone_does_not_wait() {
        // Arrange
        let failures = [ErrorKind::ConnectionAborted, ErrorKind::ConnectionReset];

        // Act
        let waited = time_to_accept_after(failures.map(io::Error::from).into()).await;

        // Assert
        assert_eq!(waited, Duration::ZERO);
    }

    #[tokio::test]
    async fn a_request_is_answered_by_the_handler_with_its_peer() {
        // Arrange
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = HttpServer::run(listener, |request, peer: SocketAddr| async move {
            json_response(
                StatusCode::OK,
                &json!({ "path": request.uri().path(), "peer": peer.ip().to_string() }),
            )
        });
        let mut stream = TcpStream::connect(address).await.unwrap();

        // Act
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();

        // Assert
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        assert!(
            answer.contains("content-type: application/json\r\n"),
            "{answer}"
        );
        assert!(
            answer.ends_with(r#"{"path":"/healthz","peer":"127.0.0.1"}"#),
            "{answer}"
        );
    }

    const KEEP_ALIVE_REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: test\r\n\r\n";

    async fn serve<H, F>(handler: H) -> (HttpServer, SocketAddr)
    where
        H: Fn() -> F + Send + Sync + 'static,
        F: Future<Output = JsonResponse> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = HttpServer::run(listener, move |_request, _peer| handler());
        (server, address)
    }

    async fn send_request(address: SocketAddr) -> TcpStream {
        let mut client = TcpStream::connect(address).await.unwrap();
        client.write_all(KEEP_ALIVE_REQUEST).await.unwrap();
        client
    }

    async fn stops_accepting(address: SocketAddr) {
        while TcpStream::connect(address).await.is_ok() {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn a_drain_waits_for_the_response_of_a_request_in_progress() {
        // Arrange
        let started = Arc::new(Notify::new());
        let finish = Arc::new(Notify::new());
        let (server, address) = serve({
            let (started, finish) = (started.clone(), finish.clone());
            move || {
                let (started, finish) = (started.clone(), finish.clone());
                async move {
                    started.notify_one();
                    finish.notified().await;
                    healthz_response()
                }
            }
        })
        .await;
        let mut client = send_request(address).await;
        started.notified().await;

        // Act
        let draining = server.drain();
        tokio::pin!(draining);
        let waited = tokio::select! {
            biased;
            () = &mut draining => false,
            () = stops_accepting(address) => true,
        };
        finish.notify_one();
        draining.await;
        let mut answer = String::new();
        client.read_to_string(&mut answer).await.unwrap();

        // Assert
        assert!(waited, "the drain ended before the handler did");
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        assert!(answer.ends_with(r#"{"status":"ok"}"#), "{answer}");
    }

    #[tokio::test]
    async fn an_idle_keep_alive_connection_does_not_hold_a_drain() {
        // Arrange
        let (server, address) = serve(|| async { healthz_response() }).await;
        let mut client = send_request(address).await;
        read_response(&mut client).await;
        tokio::time::pause();
        let started = Instant::now();

        // Act
        server.drain().await;

        // Assert
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_drain_drops_a_handler_that_never_finishes_at_the_limit() {
        // Arrange: the handler hands out a receiver that closes when it is dropped
        let (running_sender, mut running_receiver) = tokio::sync::mpsc::unbounded_channel();
        let (server, address) = serve(move || {
            let (held_sender, held_receiver) = oneshot::channel::<()>();
            running_sender.send(held_receiver).unwrap();
            async move {
                let _held = held_sender;
                std::future::pending().await
            }
        })
        .await;
        let _client = send_request(address).await;
        let mut handler_end = running_receiver.recv().await.unwrap();
        tokio::time::pause();
        let started = Instant::now();

        // Act
        server.drain().await;

        // Assert
        let waited = started.elapsed();
        assert!(waited >= DRAIN_LIMIT, "{waited:?}");
        assert!(waited < DRAIN_LIMIT + Duration::from_secs(1), "{waited:?}");
        assert_eq!(
            handler_end.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
    }

    #[tokio::test]
    async fn dropping_the_server_leaves_an_open_connection_serving() {
        // Arrange
        let (server, address) = serve(|| async { healthz_response() }).await;
        let mut client = send_request(address).await;
        read_response(&mut client).await;

        // Act
        drop(server);
        stops_accepting(address).await;
        client.write_all(KEEP_ALIVE_REQUEST).await.unwrap();
        let answer = read_response(&mut client).await;

        // Assert
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
    }

    #[tokio::test]
    async fn an_error_response_carries_the_error_code() {
        // Act
        let response = error_response(StatusCode::NOT_FOUND, "not_found");

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
        assert_eq!(body_of(response).await, r#"{"error":"not_found"}"#);
    }

    #[tokio::test]
    async fn an_empty_response_has_its_status_and_no_body() {
        // Act
        let response = empty_response(StatusCode::NO_CONTENT);

        // Assert
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(response.headers().is_empty());
        assert_eq!(body_of(response).await, "");
    }

    #[test]
    fn any_origin_is_allowed_the_given_methods_and_headers() {
        // Act
        let response = allow_any_origin(
            empty_response(StatusCode::NO_CONTENT),
            "GET, POST",
            "authorization",
        );

        // Assert
        let headers = response.headers();
        assert_eq!(headers[ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert_eq!(headers[ACCESS_CONTROL_ALLOW_METHODS], "GET, POST");
        assert_eq!(headers[ACCESS_CONTROL_ALLOW_HEADERS], "authorization");
    }

    #[test]
    fn query_params_are_decoded() {
        // Act
        let params = query_params(Some("name=a%2Fb+c&empty=&name=last"));

        // Assert
        assert_eq!(
            params,
            HashMap::from([
                ("name".to_string(), "last".to_string()),
                ("empty".to_string(), String::new()),
            ])
        );
    }

    #[test]
    fn no_query_has_no_params() {
        // Act / Assert
        assert!(query_params(None).is_empty());
    }

    fn authorization(value: &str) -> HeaderMap {
        HeaderMap::from_iter([(AUTHORIZATION, HeaderValue::from_str(value).unwrap())])
    }

    #[test]
    fn a_bearer_token_is_read_from_the_authorization_header() {
        // Act / Assert
        assert_eq!(bearer_token(&authorization("Bearer jwt")), Some("jwt"));
    }

    #[test]
    fn an_absent_empty_or_other_scheme_authorization_has_no_bearer_token() {
        // Arrange
        let headers = [
            HeaderMap::new(),
            authorization("Bearer "),
            authorization("Basic dXNlcg=="),
        ];

        // Act
        let tokens: Vec<_> = headers.iter().map(bearer_token).collect();

        // Assert
        assert_eq!(tokens, [None, None, None]);
    }

    #[tokio::test]
    async fn a_json_body_is_read() {
        // Act
        let read: Option<BTreeMap<String, u32>> =
            read_json(Full::<Bytes>::from(r#"{"a":1}"#)).await;

        // Assert
        assert_eq!(read, Some(BTreeMap::from([("a".to_string(), 1)])));
    }

    #[tokio::test]
    async fn a_body_that_is_not_json_of_the_type_is_not_read() {
        // Act
        let read: Option<BTreeMap<String, u32>> =
            read_json(Full::<Bytes>::from(r#"{"a":"b"}"#)).await;

        // Assert
        assert_eq!(read, None);
    }

    #[tokio::test]
    async fn a_body_over_the_limit_is_not_read() {
        // Arrange: valid JSON one byte over the limit
        let body = format!("\"{}\"", "a".repeat(MAX_JSON_BODY_BYTES - 1));

        // Act
        let read: Option<String> = read_json(Full::<Bytes>::from(body)).await;

        // Assert
        assert_eq!(read, None);
    }

    #[tokio::test]
    async fn a_body_that_does_not_serialize_is_sent_as_null() {
        // Arrange: JSON object keys must be strings
        let body = BTreeMap::from([((1, 2), "pair key")]);

        // Act
        let response = json_response(StatusCode::OK, &body);

        // Assert
        assert_eq!(body_of(response).await, "null");
    }

    #[tokio::test]
    async fn healthz_and_raw_json_responses_set_status_and_content_type() {
        // Act
        let healthz = healthz_response();
        let raw = raw_json_response(StatusCode::ACCEPTED, Bytes::from_static(br#"{"n":1}"#));

        // Assert
        assert_eq!(healthz.status(), StatusCode::OK);
        assert_eq!(healthz.headers()[CONTENT_TYPE], "application/json");
        assert_eq!(body_of(healthz).await, r#"{"status":"ok"}"#);
        assert_eq!(raw.status(), StatusCode::ACCEPTED);
        assert_eq!(raw.headers()[CONTENT_TYPE], "application/json");
        assert_eq!(body_of(raw).await, r#"{"n":1}"#);
    }

    #[test]
    fn client_key_reads_across_multiple_forwarded_header_lines() {
        // Arrange
        let peer: IpAddr = "10.0.0.2".parse().unwrap();
        let client: IpAddr = "203.0.113.7".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", HeaderValue::from_static("198.51.100.1"));
        headers.append(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.7, 10.0.0.2"),
        );

        // Act / Assert
        assert_eq!(client_key(&headers, peer, 0), peer);
        assert_eq!(client_key(&headers, peer, 2), client);
        assert_eq!(client_key(&headers, peer, 4), peer);
    }

    #[test]
    fn a_forwarded_ipv6_client_is_keyed_by_its_slash_64() {
        // Arrange
        let peer: IpAddr = "10.0.0.2".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.append(
            "x-forwarded-for",
            HeaderValue::from_static("2001:db8:1:2::1"),
        );

        // Act / Assert
        assert_eq!(client_key(&headers, peer, 1).to_string(), "2001:db8:1:2::");
    }

    #[test]
    fn a_client_key_is_the_ipv4_address_or_the_ipv6_slash_64() {
        // Arrange
        let key =
            |address: &str| client_key(&HeaderMap::new(), address.parse().unwrap(), 0).to_string();

        // Act / Assert
        assert_eq!(key("192.0.2.1"), "192.0.2.1");
        assert_eq!(key("::ffff:192.0.2.1"), "192.0.2.1");
        assert_eq!(key("2001:db8:1:2::1"), "2001:db8:1:2::");
        assert_eq!(key("2001:db8:1:2:ffff:ffff:ffff:ffff"), "2001:db8:1:2::");
        assert_eq!(key("2001:db8:1:3::1"), "2001:db8:1:3::");
    }
}
