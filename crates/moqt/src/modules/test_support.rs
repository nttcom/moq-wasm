use crate::modules::moqt::names::{TrackName, TrackNamespace};
pub(crate) mod answer_at_withdrawal;
pub(crate) mod connection_wrapper;
pub(crate) mod control_message_strategies;
pub(crate) mod deferred_send;
pub(crate) mod follow_steps;
pub(crate) mod holding_close;
pub(crate) mod namespace_steps;
pub(crate) mod namespace_withdraw_steps;
pub(crate) mod object_strategies;
pub(crate) mod pending_fetch_steps;
pub(crate) mod recording_transport;
pub(crate) mod retire_steps;
pub(crate) mod route_steps;
pub(crate) mod scripted_endpoint;
pub(crate) mod scripted_peer;
pub(crate) mod scripted_receive_stream;
pub(crate) mod stalled_writes;
pub(crate) mod stream_open_gate;
pub(crate) mod subscription_steps;
pub(crate) mod task_steps;
pub(crate) mod track_reader_steps;
pub(crate) mod unacknowledged_steps;
pub(crate) mod update_steps;

use std::{
    cell::RefCell,
    collections::HashMap,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use futures::FutureExt;
use tokio::sync::Notify;
use tokio_util::codec::Decoder;
use tracing::{
    Event,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
    subscriber::DefaultGuard,
};
use tracing_subscriber::{
    EnvFilter, Layer,
    filter::LevelFilter,
    layer::{Context, SubscriberExt},
    registry::LookupSpan,
};

use crate::modules::moqt::control_plane::control_messages::messages::parameters::trace_context::TEST_TRACEPARENT;
use crate::modules::moqt::control_plane::error_codes::RequestErrorCode;
use crate::modules::moqt::domains::session_events::{MAX_UNREAD_EVENTS, SessionEventSender};
use crate::modules::transport::{
    DEFAULT_CONNECTION_RECEIVE_WINDOW, DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
    accept_error::AcceptError,
    application_protocol::ApplicationProtocols,
    client_crypto::{client_crypto, client_endpoint, quic_client_config},
    connect_target::ConnectTarget,
    connect_timing::ConnectTiming,
    native::native_connection_creator::NativeConnectionCreator,
    qmux::{in_memory::InMemorySource, message_transport::MessageSource},
    reloading_certificate::ReloadingCertificate,
    transport_connection::{BoxedConnection, BoxedReceiveStream, BoxedSendStream},
    transport_connection_creator::{TransportAccepting, TransportConnectionCreator},
    transport_send_stream::{TransportSendError, TransportSendStream},
    websocket::websocket_listener::WebSocketListener,
};
use crate::namespace::NamespaceInterest;
use crate::object::{ContentExists, StreamReceiveError};

use crate::{
    CertificateVerification, ClientConfig, Endpoint, NATIVE, RequestFailure, Session, SessionEvent,
    Subscription, TrackReader, TransportProtocol,
    fetch::{Fetch, FetchDataReceiver, FetchDataSender, FetchOption},
    modules::moqt::{
        control_plane::control_messages::messages::subscribe::Subscribe,
        data_plane::{
            object::{
                datagram_field::{DatagramField, ObjectDatagramPayload},
                object_datagram::ObjectDatagram,
                subgroup::{SubgroupId, SubgroupObject},
            },
            stream::stream_sender::StreamSender,
        },
        domains::{
            connection::{
                Connection, IncomingObjectNotification, Lineage, LogicalTrackAlias, WireRequestId,
                WireTrackAlias,
            },
            session_context::SessionContext,
        },
        runtime::dispatch::incoming_object::{
            IncomingDatagram, IncomingObject, IncomingObjectReceiver,
        },
        version::{
            ControlReceiver, DEFAULT_VERSIONS, Version, application_protocols,
            draft18::{
                self,
                message_stream::{MessageDecoder, MessageReceiver},
            },
            server_application_protocols,
        },
    },
    object::{
        DataReceiver, ExtensionHeaders, ForwardingPreference, GroupOrder, KeyValuePair, Location,
        Object, ObjectStatus, StreamDataReceiver, StreamDataSenderFactory, StreamPriority,
        Subgroup, SubgroupObjectSender, SubgroupStart, TrackData, VariantType,
    },
    publish::PublishOption,
    server::{CertificateFiles, Handshake, ServerConfig, write_self_signed_cert},
    subscribe::{FilterType, SubscribeHandler, SubscribeOption, SubscribeUpdateHandler},
};

/// Key 0x4000 is in draft-18's Mandatory Track Property range (§2.5.1).
pub(crate) fn mandatory_track_properties() -> crate::TrackProperties {
    crate::TrackProperties::from_pairs(vec![KeyValuePair {
        key: 0x4000,
        value: VariantType::Even(1),
    }])
}

pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const PUBLISHER_PRIORITY: u8 = 128;
/// Well below quinn's 30 s default idle timeout and the 10 s control response
/// timeout, so a peer that is only detected as gone through either timeout
/// fails the wait.
pub(crate) const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(5);

fn init_test_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _already_initialized = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_test_writer()
        .try_init();
}

/// The certificate directories a thread asked for, removed as it ends: libtest
/// runs each test on a thread of its own.
#[derive(Default)]
struct CertDirs(Vec<PathBuf>);

impl Drop for CertDirs {
    fn drop(&mut self) {
        for dir in &self.0 {
            // The test may have removed it already.
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn temporary_cert_dir(name: &str) -> PathBuf {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    thread_local!(static CERT_DIRS: RefCell<CertDirs> = RefCell::default());
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("moqt-test-{name}-{}-{id}", std::process::id()));
    CERT_DIRS.with_borrow_mut(|dirs| dirs.0.push(dir.clone()));
    dir
}

pub(crate) const TEST_VERSIONS: &[Version] = &[Version::Draft14];

pub(crate) fn self_signed_server_config(name: &str) -> ServerConfig {
    init_test_tracing();
    let CertificateFiles {
        cert_path,
        key_path,
    } = write_self_signed_cert(&temporary_cert_dir(name), &["localhost", "127.0.0.1"]).unwrap();
    ServerConfig {
        port: 0,
        cert_path,
        key_path,
        keep_alive_interval_sec: 5,
        versions: TEST_VERSIONS.to_vec(),
        max_concurrent_bidi_streams: DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
        connection_receive_window: DEFAULT_CONNECTION_RECEIVE_WINDOW,
    }
}

pub(crate) fn server_transport_creator<C: TransportConnectionCreator>(name: &str) -> C {
    let config = self_signed_server_config(name);
    C::server(
        &config,
        server_application_protocols(&config.versions).unwrap(),
    )
    .unwrap()
}

pub(crate) async fn connect_transports(
    name: &str,
    scheme: &str,
    path: &str,
    server: ApplicationProtocols,
    client: ApplicationProtocols,
) -> (BoxedConnection, BoxedConnection) {
    let config = self_signed_server_config(name);
    connect_transports_to::<NativeConnectionCreator>(&config, scheme, path, server, client).await
}

pub(crate) async fn connect_transports_to<S: TransportConnectionCreator>(
    config: &ServerConfig,
    scheme: &str,
    path: &str,
    server: ApplicationProtocols,
    client: ApplicationProtocols,
) -> (BoxedConnection, BoxedConnection) {
    let server = S::server(config, server).unwrap();
    let url = format!(
        "{scheme}://127.0.0.1:{}{path}",
        server.local_port().unwrap()
    );
    let client = NativeConnectionCreator::client(
        &CertificateVerification::Disabled,
        client,
        DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
    )
    .unwrap();
    let target = ConnectTarget::parse(&url).unwrap();
    let mut timing = ConnectTiming::connect();
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let (client, server) =
            tokio::join!(client.create_new_transport(&target, &mut timing), async {
                server.accept_new_transport().await.unwrap().await
            });
        (client.unwrap(), server.unwrap())
    })
    .await
    .unwrap()
}

pub(crate) async fn connect_transports_for(
    name: &str,
    scheme: &str,
    version: Version,
) -> (BoxedConnection, BoxedConnection) {
    let path = if scheme == "https" { "/moq" } else { "" };
    connect_transports(
        name,
        scheme,
        path,
        server_application_protocols(&[version]).unwrap(),
        application_protocols(&[version]).unwrap(),
    )
    .await
}

pub(crate) struct WrittenUniStream {
    pub(crate) sender: BoxedSendStream,
    pub(crate) receiver: BoxedReceiveStream,
    pub(crate) connections: (BoxedConnection, BoxedConnection),
}

pub(crate) const WRITTEN: &[u8] = b"partial subgroup";

pub(crate) async fn written_uni_stream(name: &str, scheme: &str, path: &str) -> WrittenUniStream {
    let protocols = application_protocols(DEFAULT_VERSIONS).unwrap();
    let (client, server) =
        connect_transports(name, scheme, path, protocols.clone(), protocols).await;
    let mut sender = client.open_uni().await.unwrap();
    sender.send(&BytesMut::from(WRITTEN)).await.unwrap();
    let receiver = within(server.accept_uni()).await.unwrap();
    WrittenUniStream {
        sender,
        receiver,
        connections: (client, server),
    }
}

/// More than quinn's default limit of 100 concurrent streams of each kind.
const OPEN_STREAMS: usize = 120;

async fn open_bi_streams(connection: &BoxedConnection) -> anyhow::Result<Vec<impl Sized>> {
    let mut streams = Vec::with_capacity(OPEN_STREAMS);
    for _ in 0..OPEN_STREAMS {
        streams.push(connection.open_bi().await?);
    }
    Ok(streams)
}

async fn open_uni_streams(connection: &BoxedConnection) -> anyhow::Result<Vec<impl Sized>> {
    let mut streams = Vec::with_capacity(OPEN_STREAMS);
    for _ in 0..OPEN_STREAMS {
        streams.push(connection.open_uni().await?);
    }
    Ok(streams)
}

pub(crate) async fn assert_both_sides_open_streams(
    client: &BoxedConnection,
    server: &BoxedConnection,
) {
    let opened = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        tokio::try_join!(
            open_bi_streams(client),
            open_bi_streams(server),
            open_uni_streams(client),
            open_uni_streams(server),
        )
    })
    .await;
    opened.expect("every stream opens in time").unwrap();
}

pub(crate) fn spawn_native_server_handshake(
    name: &str,
) -> (u16, tokio::task::JoinHandle<Handshake>) {
    spawn_native_server_handshake_offering(name, TEST_VERSIONS)
}

pub(crate) fn spawn_native_server_handshake_offering(
    name: &str,
    versions: &[Version],
) -> (u16, tokio::task::JoinHandle<Handshake>) {
    let server_config = ServerConfig {
        versions: versions.to_vec(),
        ..self_signed_server_config(name)
    };
    let server = Endpoint::<NATIVE>::create_server(&server_config).unwrap();
    let port = server.local_port().unwrap();
    let accept = tokio::spawn(async move {
        within(async { server.accept().await.unwrap().await.unwrap() }).await
    });
    (port, accept)
}

pub(crate) fn spawn_native_server(name: &str) -> (u16, tokio::task::JoinHandle<Session>) {
    spawn_native_server_offering(name, TEST_VERSIONS)
}

pub(crate) const DRAFTS: Drafts = Drafts;

pub(crate) struct Drafts;

impl IntoIterator for Drafts {
    type Item = Version;
    type IntoIter = std::iter::Inspect<std::array::IntoIter<Version, 2>, fn(&Version)>;

    fn into_iter(self) -> Self::IntoIter {
        let announce: fn(&Version) = |version| eprintln!("running over {version:?}");
        [Version::Draft14, Version::Draft18]
            .into_iter()
            .inspect(announce)
    }
}

pub(crate) fn spawn_server(
    name: &str,
    version: Version,
) -> (u16, tokio::task::JoinHandle<Session>) {
    spawn_native_server_offering(name, &[version])
}

pub(crate) fn spawn_native_server_offering(
    name: &str,
    versions: &[Version],
) -> (u16, tokio::task::JoinHandle<Session>) {
    let (port, handshake) = spawn_native_server_handshake_offering(name, versions);
    let accept = tokio::spawn(async move {
        handshake
            .await
            .unwrap()
            .accept(&tracing::Span::current())
            .await
            .unwrap()
    });
    (port, accept)
}

#[derive(Debug)]
#[allow(non_camel_case_types)]
pub(crate) struct WEB_SOCKET_ONLY;

impl TransportProtocol for WEB_SOCKET_ONLY {
    type ConnectionCreator = WebSocketOnlyCreator;
}

pub(crate) struct WebSocketOnlyCreator {
    listener: WebSocketListener,
    port: u16,
}

#[async_trait::async_trait]
impl TransportConnectionCreator for WebSocketOnlyCreator {
    fn client(
        _: &CertificateVerification,
        _: ApplicationProtocols,
        _: u32,
    ) -> anyhow::Result<Self> {
        anyhow::bail!("a WebSocket-only endpoint is a server")
    }

    fn server(config: &ServerConfig, protocols: ApplicationProtocols) -> anyhow::Result<Self> {
        let port = config.port;
        let refusing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let listener = WebSocketListener::bind(
            port,
            ReloadingCertificate::load(Path::new(&config.cert_path), Path::new(&config.key_path))?,
            protocols,
            refusing,
        )?;
        Ok(Self { listener, port })
    }

    async fn create_new_transport(
        &self,
        _: &ConnectTarget,
        _: &mut ConnectTiming,
    ) -> anyhow::Result<BoxedConnection> {
        anyhow::bail!("a WebSocket-only endpoint is a server")
    }

    async fn accept_new_transport(&self) -> Result<TransportAccepting, AcceptError> {
        let connection: BoxedConnection = Box::new(self.listener.accept().await?);
        Ok(Box::pin(std::future::ready(Ok(connection))))
    }

    fn refuse_new_connections(&self) {}

    async fn wait_idle(&self) {}

    fn local_port(&self) -> anyhow::Result<u16> {
        Ok(self.port)
    }
}

pub(crate) struct UdpBlockedServer {
    pub(crate) port: u16,
    pub(crate) server: Endpoint<WEB_SOCKET_ONLY>,
    _udp: std::net::UdpSocket,
}

pub(crate) fn udp_blocked_server(name: &str) -> UdpBlockedServer {
    let config = self_signed_server_config(name);
    loop {
        let udp = std::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = udp.local_addr().unwrap().port();
        let config = ServerConfig {
            port,
            ..config.clone()
        };
        if let Ok(server) = Endpoint::<WEB_SOCKET_ONLY>::create_server(&config) {
            return UdpBlockedServer {
                port,
                server,
                _udp: udp,
            };
        }
    }
}

pub(crate) struct SlowUdpPath {
    pub(crate) port: u16,
    _tcp: std::net::TcpListener,
    forward: tokio::task::JoinHandle<()>,
}

impl Drop for SlowUdpPath {
    fn drop(&mut self) {
        self.forward.abort();
    }
}

pub(crate) async fn slow_udp_path(server_port: u16, delay: Duration) -> SlowUdpPath {
    loop {
        let client_side = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = client_side.local_addr().unwrap().port();
        let Ok(tcp) = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)) else {
            continue;
        };
        let server_side = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        server_side
            .connect((Ipv4Addr::LOCALHOST, server_port))
            .await
            .unwrap();
        let forward = tokio::spawn(forward_late(
            Arc::new(client_side),
            Arc::new(server_side),
            delay,
        ));
        return SlowUdpPath {
            port,
            _tcp: tcp,
            forward,
        };
    }
}

async fn forward_late(
    client_side: Arc<tokio::net::UdpSocket>,
    server_side: Arc<tokio::net::UdpSocket>,
    delay: Duration,
) {
    let mut buffer = vec![0; 65536];
    let Ok((len, client)) = client_side.recv_from(&mut buffer).await else {
        return;
    };
    let replies = {
        let client_side = client_side.clone();
        let server_side = server_side.clone();
        tokio::spawn(async move {
            let mut buffer = vec![0; 65536];
            while let Ok(len) = server_side.recv(&mut buffer).await {
                let _ = client_side.send_to(&buffer[..len], client).await;
            }
        })
    };
    let mut datagram = buffer[..len].to_vec();
    loop {
        let server_side = server_side.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = server_side.send(&datagram).await;
        });
        let Ok((len, _)) = client_side.recv_from(&mut buffer).await else {
            break;
        };
        datagram = buffer[..len].to_vec();
    }
    replies.abort();
}

/// Speaks QUIC and TLS only: it opens no stream.
pub(crate) async fn quic_peer(
    crypto: quinn::rustls::ClientConfig,
    port: u16,
    alpn: &str,
) -> Result<quinn::Connection, quinn::ConnectionError> {
    let config = quic_client_config(
        crypto,
        vec![alpn.as_bytes().to_vec()],
        DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
    )
    .unwrap();
    let address = (Ipv4Addr::LOCALHOST, port).into();
    client_endpoint()
        .unwrap()
        .connect_with(config, address, "localhost")
        .unwrap()
        .await
}

pub(crate) async fn silent_quic_peer(port: u16, alpn: &str) -> quinn::Connection {
    let crypto = client_crypto(&CertificateVerification::Disabled).unwrap();
    quic_peer(crypto, port, alpn).await.unwrap()
}

pub(crate) fn native_client_with_config(config: ClientConfig) -> Endpoint<NATIVE> {
    Endpoint::<NATIVE>::create_client(&config).unwrap()
}

pub(crate) fn client_with_config(config: ClientConfig, version: Version) -> Endpoint<NATIVE> {
    native_client_with_config(ClientConfig {
        versions: vec![version],
        ..config
    })
}

pub(crate) fn insecure_client_config() -> ClientConfig {
    ClientConfig {
        certificate_verification: CertificateVerification::Disabled,
        follow_go_away: false,
        ..ClientConfig::default()
    }
}

pub(crate) fn native_client() -> Endpoint<NATIVE> {
    native_client_with_config(insecure_client_config())
}

pub(crate) async fn connect_sessions(
    url: &str,
    accept: tokio::task::JoinHandle<Session>,
) -> anyhow::Result<(Session, Session)> {
    connect_sessions_from(&native_client(), url, accept).await
}

pub(crate) async fn connect_sessions_from<T: TransportProtocol>(
    client: &Endpoint<T>,
    url: &str,
    accept: tokio::task::JoinHandle<Session>,
) -> anyhow::Result<(Session, Session)> {
    let client = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        client.connect(url).await?.await
    })
    .await??;
    let server = tokio::time::timeout(HANDSHAKE_TIMEOUT, accept).await??;
    Ok((client, server))
}

pub(crate) fn wire_noise() -> impl Iterator<Item = Vec<u8>> {
    const STRINGS: usize = 256;
    const MAX_LENGTH: u64 = 48;
    const SIZE_EDGES: [u8; 17] = [
        0x3f, 0x40, 0x7f, 0x80, 0xbf, 0xc0, 0xdf, 0xe0, 0xef, 0xf0, 0xf7, 0xf8, 0xfb, 0xfc, 0xfd,
        0xfe, 0xff,
    ];
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    (0..STRINGS).map(move |_| {
        (0..next() % MAX_LENGTH)
            .map(|_| {
                let random = next();
                let byte = (random >> 8) as u8;
                match random % 8 {
                    0 => byte,
                    1 => SIZE_EDGES[usize::from(byte) % SIZE_EDGES.len()],
                    _ => byte % 8,
                }
            })
            .collect()
    })
}

pub(crate) fn decode_stream<D: Decoder>(mut decoder: D, bytes: &[u8]) {
    let (first, rest) = bytes.split_at(bytes.len() / 2);
    let mut buffer = BytesMut::from(first);
    let mut frames_left = bytes.len();
    let mut read = |buffer: &mut BytesMut, at_end: bool| loop {
        let frame = if at_end {
            decoder.decode_eof(buffer)
        } else {
            decoder.decode(buffer)
        };
        match frame {
            Ok(Some(_)) => {
                frames_left = frames_left
                    .checked_sub(1)
                    .expect("the decoder returns frames without taking bytes");
            }
            Ok(None) => return true,
            Err(_) => return false,
        }
    };
    if !read(&mut buffer, false) {
        return;
    }
    buffer.extend_from_slice(rest);
    if read(&mut buffer, false) {
        read(&mut buffer, true);
    }
}

pub(crate) fn cuts() -> impl proptest::strategy::Strategy<Value = Vec<proptest::sample::Index>> {
    proptest::collection::vec(proptest::prelude::any::<proptest::sample::Index>(), 0..16)
}

pub(crate) fn decode_in_chunks<D>(
    mut decoder: D,
    bytes: &[u8],
    cuts: &[proptest::sample::Index],
) -> Vec<D::Item>
where
    D: Decoder,
    D::Error: std::fmt::Debug,
{
    let mut offsets: Vec<usize> = cuts
        .iter()
        .map(|cut| cut.index(bytes.len() + 1))
        .chain([0, bytes.len()])
        .collect();
    offsets.sort_unstable();
    let mut buffer = BytesMut::new();
    let mut frames = Vec::new();
    for chunk in offsets.windows(2) {
        buffer.extend_from_slice(&bytes[chunk[0]..chunk[1]]);
        while let Some(frame) = decoder.decode(&mut buffer).unwrap() {
            frames.push(frame);
        }
    }
    while let Some(frame) = decoder.decode_eof(&mut buffer).unwrap() {
        frames.push(frame);
    }
    frames
}

const NO_EVENT_TIMEOUT: Duration = Duration::from_millis(300);

pub(crate) async fn unread_events_at_the_limit(session: &Session) -> usize {
    let events = &session.publisher().session.event_sender;
    within(async {
        while events.unread() < MAX_UNREAD_EVENTS {
            tokio::task::yield_now().await;
        }
    })
    .await;
    tokio::time::sleep(NO_EVENT_TIMEOUT).await;
    events.unread()
}

#[derive(Debug, Clone, Default)]
pub(crate) struct StallingSendStream {
    pub(crate) written: Arc<Mutex<Vec<u8>>>,
    pub(crate) half_written: Arc<Notify>,
    pub(crate) release: Arc<Notify>,
}

#[async_trait::async_trait]
impl TransportSendStream for StallingSendStream {
    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        let (first, rest) = buffer.split_at(buffer.len() / 2);
        self.written.lock().unwrap().extend_from_slice(first);
        self.half_written.notify_one();
        self.release.notified().await;
        self.written.lock().unwrap().extend_from_slice(rest);
        Ok(())
    }

    fn close(&mut self) -> Result<(), TransportSendError> {
        Ok(())
    }

    async fn reset(&mut self, _error_code: u64) -> Result<(), TransportSendError> {
        Ok(())
    }

    fn set_priority(&mut self, _priority: i32) -> Result<(), TransportSendError> {
        Ok(())
    }

    fn poll_stopped(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<u64>> {
        std::task::Poll::Pending
    }

    fn is_stopped(&mut self) -> bool {
        false
    }
}

/// Long enough, on the paused clock, for every task to run until it waits.
pub(crate) const SETTLED: Duration = Duration::from_millis(1);

pub(crate) async fn settle() {
    tokio::time::sleep(SETTLED).await;
}

pub(crate) async fn within<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(HANDSHAKE_TIMEOUT, future)
        .await
        .expect("the exchange timed out")
}

pub(crate) async fn next_event(session: &Session) -> SessionEvent {
    within(session.receive_event()).await.unwrap()
}

pub(crate) const NEW_GROUP_AFTER: u64 = 5;
pub(crate) const SUBSCRIBER_PRIORITY: u8 = 7;

pub(crate) async fn start_subscribe_group_start(
    client: &Session,
    server: &Session,
    content_exists: ContentExists,
    dynamic_groups: bool,
) -> (TrackReader, Subscription) {
    let mut subscriber = client.subscriber();
    let request = tokio::spawn(async move {
        subscriber
            .subscribe_group_start(
                TrackNamespace::from(["ns"]),
                "track".into(),
                NEW_GROUP_AFTER,
                SubscribeOption {
                    subscriber_priority: SUBSCRIBER_PRIORITY,
                    ..SubscribeOption::default()
                },
            )
            .await
    });
    let SessionEvent::Subscribe(mut handler) = next_event(server).await else {
        panic!("expected SUBSCRIBE from the client");
    };
    handler.track_properties.set_dynamic_groups(dynamic_groups);
    let alias = handler.ok(Duration::ZERO, content_exists).await.unwrap();
    let (_, reader) = request.await.unwrap().unwrap();
    (reader, handler.into_subscription(alias))
}

pub(crate) fn largest(group_id: u64, object_id: u64) -> ContentExists {
    ContentExists::True {
        location: location(group_id, object_id),
    }
}

pub(crate) async fn subscribe_requested(
    client: &Session,
    server: &Session,
    option: SubscribeOption,
) -> (
    tokio::task::JoinHandle<Result<Subscription, RequestFailure>>,
    SubscribeHandler,
) {
    let mut subscriber = client.subscriber();
    let request = tokio::spawn(async move {
        subscriber
            .subscribe(TrackNamespace::from(["ns"]), "track".into(), option)
            .await
    });
    let SessionEvent::Subscribe(handler) = next_event(server).await else {
        panic!("expected SUBSCRIBE");
    };
    (request, handler)
}

pub(crate) fn is_notified(notify: &Notify) -> bool {
    notify.notified().now_or_never().is_some()
}

pub(crate) async fn notified_within(notify: &Notify, duration: Duration) -> bool {
    tokio::time::timeout(duration, notify.notified())
        .await
        .is_ok()
}

pub(crate) async fn send_without_waiting<F: Future + Unpin>(
    request: &mut F,
    peer: &Session,
) -> SessionEvent {
    tokio::select! {
        _ = request => panic!("the request completed before the peer received it"),
        event = within(peer.receive_event()) => event.unwrap(),
    }
}

pub(crate) async fn wait_for_draft14_response(session: &SessionContext, request_id: u64) {
    within(async {
        while session
            .connection()
            .control
            .awaits_draft14_response(WireRequestId::new(request_id))
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

pub(crate) async fn raw_draft18_subscribe(
    session: &Session,
    track_namespace: &TrackNamespace,
    track_name: &TrackName,
) -> (StreamSender, MessageReceiver) {
    let connection = session.context().connection();
    let request_id = connection.control.take_request_id().await;
    let (send_stream, receive_stream) = connection.transport.open_bi().await.unwrap();
    let sender = StreamSender::new(send_stream);
    let subscribe = draft18::messages::encode_subscribe(&Subscribe {
        request_id: request_id.get(),
        track_namespace: track_namespace.clone(),
        track_name: track_name.clone(),
        subscriber_priority: 128,
        group_order: GroupOrder::Ascending,
        forward: true,
        filter_type: FilterType::LargestObject,
        authorization_tokens: vec![],
        delivery_timeout: None,
        rendezvous_timeout: None,
        trace_context: None,
        new_group_request: None,
    })
    .unwrap();
    sender.send(&subscribe).await.unwrap();
    (sender, MessageReceiver::new(receive_stream, MessageDecoder))
}

pub(crate) async fn wait_for_control_delivery(sender: &Session, receiver: &Session) {
    let _pending = sender
        .publisher()
        .begin_publish_namespace(TrackNamespace::from(["delivery-marker"]))
        .await
        .unwrap();
    let SessionEvent::PublishNamespace(_) = next_event(receiver).await else {
        panic!("expected the PUBLISH_NAMESPACE sent as a delivery marker");
    };
}

pub(crate) async fn receive_disconnected(session: &Session) -> anyhow::Result<()> {
    tokio::time::timeout(DISCONNECT_TIMEOUT, async {
        while !matches!(session.receive_event().await?, SessionEvent::Disconnected()) {}
        anyhow::Ok(())
    })
    .await?
}

pub(crate) async fn spawn_connected_native_sessions(name: &str) -> (Session, Session) {
    let (port, accept) = spawn_native_server(name);
    connect_sessions(&format!("moqt://127.0.0.1:{port}"), accept)
        .await
        .unwrap()
}

pub(crate) async fn connected_client_sessions(
    name: &str,
) -> (crate::client::Session, crate::client::Session) {
    let (client, server) = spawn_connected_native_sessions(name).await;
    (
        crate::client::Session::new(client),
        crate::client::Session::new(server),
    )
}

pub(crate) async fn connected_sessions(name: &str, version: Version) -> (Session, Session) {
    connected_sessions_over(name, version, "moqt").await
}

pub(crate) async fn spawn_connected_draft18_sessions(
    name: &str,
    scheme: &str,
) -> (Session, Session) {
    connected_sessions_over(name, Version::Draft18, scheme).await
}

use crate::modules::in_memory_sessions;
pub(crate) use crate::modules::in_memory_sessions::{connect_in_memory, in_memory_transports};

pub(crate) async fn in_memory_draft18_sessions() -> (Session, Session) {
    in_memory_draft18_sessions_wrapping(|transport| transport).await
}

pub(crate) async fn in_memory_draft18_sessions_wrapping(
    wrap: impl FnOnce(BoxedConnection) -> BoxedConnection,
) -> (Session, Session) {
    init_test_tracing();
    within(in_memory_sessions::in_memory_draft18_sessions_wrapping(
        wrap,
    ))
    .await
}

/// A connection of a client session over in-memory transports, and the
/// server session at its other end.
pub(crate) async fn in_memory_connection<S: MessageSource>(
    version: Version,
    wrap_client_source: impl FnOnce(InMemorySource) -> S,
    lineage: Lineage,
    event_sender: SessionEventSender,
) -> (Connection, ControlReceiver, Session) {
    let (client, server) = in_memory_transports(version, wrap_client_source).await;
    let ((control, control_receiver), server) =
        within(connect_in_memory(&client, server, version)).await;
    let connection = Connection::new(client, control, false, lineage, event_sender);
    (connection, control_receiver, server)
}

pub(crate) async fn connected_sessions_over(
    name: &str,
    version: Version,
    scheme: &str,
) -> (Session, Session) {
    let (port, accept) = spawn_server(name, version);
    let client = client_with_config(insecure_client_config(), version);
    let path = if scheme == "https" { "/moq" } else { "" };
    connect_sessions_from(
        &client,
        &format!("{scheme}://127.0.0.1:{port}{path}"),
        accept,
    )
    .await
    .unwrap()
}

pub(crate) async fn accept_namespace(server: &Session) {
    let SessionEvent::PublishNamespace(handler) = next_event(server).await else {
        panic!("expected PUBLISH_NAMESPACE");
    };
    handler.ok().await.unwrap();
}

pub(crate) async fn open_bidi_streams(
    session: &Session,
    count: usize,
) -> Vec<(BoxedSendStream, BoxedReceiveStream)> {
    let connection = session.publisher().session.connection();
    let mut streams = Vec::with_capacity(count);
    for _ in 0..count {
        streams.push(connection.transport.open_bi().await.unwrap());
    }
    streams
}

pub(crate) async fn use_up_bidi_streams(
    session: &Session,
) -> Vec<(BoxedSendStream, BoxedReceiveStream)> {
    let connection = session.publisher().session.connection();
    let mut streams = Vec::new();
    while let Some(stream) = connection.transport.try_open_bi().await.unwrap() {
        streams.push(stream);
    }
    streams
}

pub(crate) async fn spawn_connected_native_sessions_following_go_away(
    name: &str,
) -> (Session, Session) {
    let (port, accept) = spawn_native_server(name);
    let endpoint = native_client_with_config(ClientConfig {
        certificate_verification: CertificateVerification::Disabled,
        follow_go_away: true,
        ..ClientConfig::default()
    });
    connect_sessions_from(&endpoint, &format!("moqt://127.0.0.1:{port}"), accept)
        .await
        .unwrap()
}

pub(crate) async fn spawn_connected_draft18_sessions_following_go_away(
    name: &str,
) -> (Session, Session) {
    connected_sessions_following_go_away(name, Version::Draft18).await
}

pub(crate) async fn connected_sessions_following_go_away(
    name: &str,
    version: Version,
) -> (Session, Session) {
    let (port, accept) = spawn_server(name, version);
    let endpoint = client_with_config(
        ClientConfig {
            certificate_verification: CertificateVerification::Disabled,
            follow_go_away: true,
            ..ClientConfig::default()
        },
        version,
    );
    connect_sessions_from(&endpoint, &format!("moqt://127.0.0.1:{port}"), accept)
        .await
        .unwrap()
}

/// `client` unsubscribes the namespaces `server` announces to it: every
/// announcement it was told of is withdrawn once, under a reported Request ID.
pub(crate) async fn assert_unsubscribe_namespace_reports_its_withdrawals(
    client: &Session,
    server: &Session,
) {
    // Arrange: live/late may reach the client before or after it unsubscribes
    subscribe_namespace_accepted(client, server, &["live"], NamespaceInterest::Namespaces).await;
    let publisher = server.publisher();
    publisher
        .publish_namespace(TrackNamespace::from(["live", "room"]))
        .await
        .unwrap();
    let SessionEvent::PublishNamespace(room) = next_event(client).await else {
        panic!("expected PUBLISH_NAMESPACE");
    };
    publisher
        .publish_namespace(TrackNamespace::from(["live", "late"]))
        .await
        .unwrap();

    // Act
    let ended = client
        .subscriber()
        .unsubscribe_namespace(TrackNamespace::from(["live"]))
        .await
        .unwrap();
    let mut announced = vec![room.request_id()];
    let mut withdrawn = Vec::new();
    while let Ok(event) =
        tokio::time::timeout(std::time::Duration::from_millis(500), next_event(client)).await
    {
        match event {
            SessionEvent::PublishNamespace(handler) => announced.push(handler.request_id()),
            SessionEvent::PublishNamespaceDone(done) => withdrawn.push(done.request_id.unwrap()),
            event => panic!("unexpected event {event:?}"),
        }
    }

    // Assert: every namespace announced is withdrawn once, under a reported Request ID
    let sorted = |mut ids: Vec<u64>| {
        ids.sort_unstable();
        ids
    };
    assert!(ended.contains(&room.request_id()));
    assert_eq!(sorted(ended.clone()), sorted(announced));
    assert_eq!(sorted(ended), sorted(withdrawn));
}

pub(crate) async fn subscribe_namespace_accepted(
    client: &Session,
    server: &Session,
    prefix: &[&str],
    interest: NamespaceInterest,
) {
    let subscriber = client.subscriber();
    let (subscribed, ()) = tokio::join!(
        subscriber.subscribe_namespace(TrackNamespace::from(prefix), interest),
        async {
            let SessionEvent::SubscribeNameSpace(handler) = next_event(server).await else {
                panic!("expected SUBSCRIBE_NAMESPACE");
            };
            handler.ok().await.unwrap();
        }
    );
    subscribed.unwrap();
}

pub(crate) async fn accept_publish(server: &Session) -> Subscription {
    let SessionEvent::Publish(handler) = next_event(server).await else {
        panic!("expected PUBLISH from the client");
    };
    let subscription = handler
        .ok(128, FilterType::LargestObject, true)
        .await
        .unwrap();
    handler.accept_data_receiver().await;
    subscription
}

pub(crate) struct PublishedTrack {
    pub(crate) client: Session,
    pub(crate) server: Session,
    pub(crate) published: Subscription,
    pub(crate) accepted: Subscription,
}

pub(crate) async fn published_track(name: &str) -> PublishedTrack {
    let (client, server) = spawn_connected_native_sessions(name).await;
    published_track_between(client, server).await
}

pub(crate) async fn published_track_over(name: &str, version: Version) -> PublishedTrack {
    let (client, server) = connected_sessions(name, version).await;
    published_track_between(client, server).await
}

pub(crate) async fn published_track_between(client: Session, server: Session) -> PublishedTrack {
    let publisher = client.publisher();
    let (published, accepted) = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        tokio::join!(
            publisher.publish(
                TrackNamespace::from(["ns"]),
                "track".into(),
                PublishOption::default()
            ),
            accept_publish(&server)
        )
    })
    .await
    .unwrap();
    PublishedTrack {
        client,
        server,
        published: published.unwrap(),
        accepted,
    }
}

pub(crate) struct SubscribedTrack {
    pub(crate) client: Session,
    pub(crate) server: Session,
    pub(crate) subscription: Subscription,
}

pub(crate) async fn subscribed_track(name: &str, version: Version) -> SubscribedTrack {
    let (client, server) = connected_sessions(name, version).await;
    let mut subscriber = client.subscriber();
    let (subscribed, ()) = within(async {
        tokio::join!(
            subscriber.subscribe(
                TrackNamespace::from(["ns"]),
                "track".into(),
                SubscribeOption::default()
            ),
            async {
                let SessionEvent::Subscribe(handler) = next_event(&server).await else {
                    panic!("expected SUBSCRIBE from the client");
                };
                handler
                    .ok(Duration::ZERO, crate::object::ContentExists::False)
                    .await
                    .unwrap();
            }
        )
    })
    .await;
    SubscribedTrack {
        client,
        server,
        subscription: subscribed.unwrap(),
    }
}

pub(crate) async fn received_subscribe_update(track: &PublishedTrack) -> SubscribeUpdateHandler {
    let subscriber = track.server.subscriber();
    sent_update(
        subscriber.update_forward(&track.accepted, true),
        &track.client,
    )
    .await
}

pub(crate) async fn sent_update(
    update: impl Future<Output = anyhow::Result<()>>,
    peer: &Session,
) -> SubscribeUpdateHandler {
    let mut update = std::pin::pin!(update);
    let mut sent = false;
    loop {
        tokio::select! {
            result = &mut update, if !sent => {
                result.unwrap();
                sent = true;
            }
            event = within(peer.receive_event()) => {
                let event = event.unwrap();
                let SessionEvent::SubscribeUpdate(handler) = event else {
                    panic!("expected SUBSCRIBE_UPDATE, got {event:?}");
                };
                return handler;
            }
        }
    }
}

pub(crate) fn object_with_extensions() -> Object {
    Object {
        location: Location {
            group_id: 16_384,
            object_id: 16_385,
        },
        forwarding: ForwardingPreference::Subgroup { subgroup_id: 3 },
        publisher_priority: 7,
        status: ObjectStatus::Normal,
        // In ascending key order, as draft-18 delta-encodes them (§1.4.3).
        extension_headers: ExtensionHeaders::new(vec![
            KeyValuePair {
                key: 0x0d,
                value: VariantType::Odd(Bytes::from_static(b"\x00\xff\x7f")),
            },
            KeyValuePair {
                key: 0x10,
                value: VariantType::Even(16_384),
            },
            KeyValuePair {
                key: 0x21,
                value: VariantType::Odd(Bytes::from_static(b"\x01\x00\x80")),
            },
            KeyValuePair {
                key: 0x21,
                value: VariantType::Odd(Bytes::from_static(b"\x02\xff")),
            },
        ]),
        payload: Bytes::from_static(b"\x00object\xff"),
        ends_group: false,
    }
}

pub(crate) struct OpenSubgroup {
    pub(crate) sender: SubgroupObjectSender,
    group_id: u64,
    next_object_id: u64,
}

pub(crate) async fn open_subgroup(
    factory: &StreamDataSenderFactory,
    group_id: u64,
) -> OpenSubgroup {
    try_open_subgroup(factory, group_id).await.unwrap()
}

pub(crate) async fn try_open_subgroup(
    factory: &StreamDataSenderFactory,
    group_id: u64,
) -> anyhow::Result<OpenSubgroup> {
    let sender = factory
        .next(StreamPriority::NEUTRAL)
        .await?
        .start(SubgroupStart {
            group_id,
            subgroup_id: 0,
            publisher_priority: PUBLISHER_PRIORITY,
            ends_group: false,
            first_object: false,
        })
        .await?;
    Ok(OpenSubgroup {
        sender,
        group_id,
        next_object_id: 0,
    })
}

pub(crate) async fn send_payload(subgroup: &mut OpenSubgroup, payload: &'static [u8]) {
    try_send_payload(subgroup, payload).await.unwrap();
}

pub(crate) async fn try_send_payload(
    subgroup: &mut OpenSubgroup,
    payload: &'static [u8],
) -> anyhow::Result<()> {
    let object = Object {
        location: Location {
            group_id: subgroup.group_id,
            object_id: subgroup.next_object_id,
        },
        forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
        publisher_priority: PUBLISHER_PRIORITY,
        status: ObjectStatus::Normal,
        extension_headers: ExtensionHeaders::default(),
        payload: Bytes::from_static(payload),
        ends_group: false,
    };
    subgroup.next_object_id += 1;
    subgroup.sender.send_object(&object).await?;
    Ok(())
}

pub(crate) async fn open_raw_subgroup(
    factory: &StreamDataSenderFactory,
    group_id: u64,
    subgroup_id: SubgroupId,
) -> SubgroupObjectSender {
    factory
        .next(StreamPriority::NEUTRAL)
        .await
        .unwrap()
        .start_raw(group_id, subgroup_id, PUBLISHER_PRIORITY)
        .await
        .unwrap()
}

pub(crate) async fn send_raw_payload(sender: &mut SubgroupObjectSender, payload: &'static [u8]) {
    sender
        .send_raw(0, SubgroupObject::Payload(Bytes::from_static(payload)))
        .await
        .unwrap();
}

pub(crate) async fn send_subgroup_object(
    session: &Session,
    subscription: &Subscription,
    object: &Object,
) {
    let ForwardingPreference::Subgroup { subgroup_id } = object.forwarding else {
        panic!("expected an object forwarded on a subgroup stream");
    };
    let mut sender = session
        .publisher()
        .create_stream(subscription)
        .next(StreamPriority::NEUTRAL)
        .await
        .unwrap()
        .start(SubgroupStart {
            group_id: object.location.group_id,
            subgroup_id,
            publisher_priority: object.publisher_priority,
            ends_group: false,
            first_object: false,
        })
        .await
        .unwrap();
    sender.send_object(object).await.unwrap();
    sender.close().await.unwrap();
}

pub(crate) async fn read_subgroup_objects(receiver: &mut StreamDataReceiver) -> Vec<Object> {
    let mut objects = Vec::new();
    while let Some(received) = receiver.receive().await.unwrap() {
        if let Subgroup::Object(object) = received {
            objects.push(object);
        }
    }
    objects
}

pub(crate) async fn first_subgroup_stream(
    server: &Session,
    subscription: &Subscription,
) -> StreamDataReceiver {
    next_subgroup(&mut data_receiver(server, subscription).await).await
}

pub(crate) async fn data_receiver(server: &Session, subscription: &Subscription) -> DataReceiver {
    server
        .subscriber()
        .accept_data_receiver(subscription)
        .await
        .unwrap()
}

pub(crate) async fn next_subgroup(receiver: &mut DataReceiver) -> StreamDataReceiver {
    match receiver.next().await.unwrap() {
        Some(TrackData::Subgroup(stream)) => stream,
        other => panic!("expected a subgroup stream, got {other:?}"),
    }
}

pub(crate) async fn next_datagram(receiver: &mut DataReceiver) -> Object {
    match receiver.next().await.unwrap() {
        Some(TrackData::Datagram(object)) => object,
        other => panic!("expected a datagram, got {other:?}"),
    }
}

pub(crate) async fn subscribed_track_reader(
    server: &Session,
    subscription: &Subscription,
) -> TrackReader {
    TrackReader::new(data_receiver(server, subscription).await)
}

pub(crate) async fn fetch_answered_with(
    track: &PublishedTrack,
    answer: &Object,
) -> Result<Fetch, StreamReceiveError> {
    let mut subscriber = track.server.subscriber();
    let end = location(answer.location.group_id + 1, 0);
    let (handle, sender) = within(async {
        tokio::join!(
            subscriber.fetch(
                TrackNamespace::from(["ns"]),
                "track".into(),
                location(0, 0),
                end,
                FetchOption::default(),
            ),
            async {
                let handler = loop {
                    match next_event(&track.client).await {
                        SessionEvent::Fetch(handler) => break handler,
                        SessionEvent::FetchCancel(_) => continue,
                        _ => panic!("expected FETCH from the server"),
                    }
                };
                handler.ok(false, end).await.unwrap();
                track
                    .client
                    .publisher()
                    .create_fetch_stream(handler.request_id)
                    .await
                    .unwrap()
            }
        )
    })
    .await;
    sender.send_object(answer).await.unwrap();
    let mut receiver = within(subscriber.accept_fetch_receiver(&handle.unwrap()))
        .await
        .unwrap();
    within(receiver.receive()).await
}

pub(crate) async fn read_fetch_objects(
    receiver: &mut FetchDataReceiver,
) -> Vec<crate::object::Object> {
    let mut objects = Vec::new();
    loop {
        match receiver.receive().await.unwrap() {
            Fetch::Object(object) => objects.push(object),
            Fetch::UnknownRange { last } => panic!("unexpected unknown range through {last:?}"),
            Fetch::End => return objects,
        }
    }
}

pub(crate) fn datagram_object() -> crate::object::Object {
    object_datagram(0).into_object()
}

pub(crate) fn object_datagram(track_alias: u64) -> ObjectDatagram {
    ObjectDatagram::new(
        track_alias,
        0,
        DatagramField {
            object_id: Some(0),
            publisher_priority: PUBLISHER_PRIORITY,
            extension_headers: None,
            end_of_group: false,
            payload: ObjectDatagramPayload::Payload(Bytes::from_static(b"object")),
        },
    )
}

pub(crate) async fn notify_datagram(
    context: &SessionContext,
    track_alias: u64,
) -> IncomingObjectNotification {
    context
        .connection()
        .notify_incoming_object(
            WireTrackAlias::new(track_alias),
            IncomingObject::Datagram(IncomingDatagram::new(
                datagram_object(),
                context.connection().control.version(),
            )),
        )
        .await
}

pub(crate) async fn register_and_take_data_receiver(
    context: &SessionContext,
    request_id: u64,
    track_alias: u64,
) -> IncomingObjectReceiver {
    let logical_alias = context
        .register_data_receiver(
            &context.connection(),
            WireRequestId::new(request_id),
            WireTrackAlias::new(track_alias),
        )
        .await
        .unwrap();
    take_data_receiver(context, logical_alias.get()).await
}

pub(crate) async fn take_data_receiver(
    context: &SessionContext,
    track_alias: u64,
) -> IncomingObjectReceiver {
    context
        .receiver_map
        .lock()
        .await
        .remove(&LogicalTrackAlias::new(track_alias))
        .unwrap()
        .receiver
}

pub(crate) fn subscription(request_id: u64, track_alias: u64) -> Subscription {
    Subscription::SubscriberInitiated(crate::SubscriberInitiatedSubscription {
        request_id,
        track_namespace: TrackNamespace::from(["ns"]),
        track_name: TrackName::from("track"),
        track_alias,
        expires: Duration::ZERO,
        group_order: crate::object::GroupOrder::Ascending,
        content_exists: crate::object::ContentExists::False,
        subscriber_priority: 128,
        forward: true,
        filter_type: crate::subscribe::FilterType::LargestObject,
        track_properties: Default::default(),
        last_update: crate::LastSubscribeUpdate::default(),
        end: crate::SubscriptionEnd::default(),
    })
}

pub(crate) struct Rejection {
    pub(crate) code: RequestErrorCode,
    pub(crate) reason: String,
}

pub(crate) fn rejection<T, E: Into<anyhow::Error>>(result: Result<T, E>) -> Rejection {
    let Err(error) = result else {
        panic!("expected the request to fail");
    };
    let error: anyhow::Error = error.into();
    match error
        .chain()
        .find_map(|cause| cause.downcast_ref::<RequestFailure>())
    {
        Some(RequestFailure::Rejected { code, reason, .. }) => Rejection {
            code: *code,
            reason: reason.clone(),
        },
        _ => panic!("expected a rejection, got {error:#}"),
    }
}

pub(crate) const fn location(group_id: u64, object_id: u64) -> crate::object::Location {
    crate::object::Location {
        group_id,
        object_id,
    }
}

pub(crate) async fn send_until_stopped(sender: &FetchDataSender) -> anyhow::Error {
    loop {
        if let Err(error) = sender.send_object(&object_with_extensions()).await {
            return error;
        }
        tokio::task::yield_now().await;
    }
}

pub(crate) struct FetchedStream {
    _client: Session,
    _server: Session,
    pub(crate) sender: FetchDataSender,
    pub(crate) receiver: FetchDataReceiver,
}

pub(crate) async fn fetched_stream(name: &str) -> FetchedStream {
    let (client, server) = spawn_connected_native_sessions(name).await;
    fetched_stream_between(client, server).await
}

pub(crate) async fn fetched_draft18_stream(name: &str) -> FetchedStream {
    let (client, server) = spawn_connected_draft18_sessions(name, "moqt").await;
    fetched_stream_between(client, server).await
}

async fn fetched_stream_between(client: Session, server: Session) -> FetchedStream {
    let mut subscriber = client.subscriber();
    let end = location(16_385, 0);
    let (handle, sender) = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        tokio::join!(
            subscriber.fetch(
                TrackNamespace::from(["ns"]),
                "track".into(),
                location(0, 0),
                end,
                FetchOption::default(),
            ),
            async {
                let SessionEvent::Fetch(handler) = next_event(&server).await else {
                    panic!("expected FETCH from the client");
                };
                handler.ok(true, end).await.unwrap();
                server
                    .publisher()
                    .create_fetch_stream(handler.request_id)
                    .await
                    .unwrap()
            }
        )
    })
    .await
    .unwrap();
    let receiver = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        subscriber.accept_fetch_receiver(&handle.unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    FetchedStream {
        _client: client,
        _server: server,
        sender,
        receiver,
    }
}

#[derive(Clone)]
pub(crate) struct Captured {
    name: String,
    fields: HashMap<String, String>,
    span: Option<String>,
    level: Option<tracing::Level>,
}

impl Captured {
    pub(crate) fn field(&self, name: &str) -> Option<&str> {
        self.fields.get(name).map(String::as_str)
    }

    pub(crate) fn span(&self) -> Option<&str> {
        self.span.as_deref()
    }

    pub(crate) fn level(&self) -> Option<tracing::Level> {
        self.level
    }
}

#[derive(Clone, Default)]
pub(crate) struct CapturedTelemetry {
    closed_spans: Arc<Mutex<Vec<Captured>>>,
    events: Arc<Mutex<Vec<Captured>>>,
}

impl CapturedTelemetry {
    pub(crate) fn closed_spans(&self, name: &str) -> Vec<Captured> {
        named(&self.closed_spans, name)
    }

    pub(crate) fn events(&self, message: &str) -> Vec<Captured> {
        named(&self.events, message)
    }
}

fn named(captured: &Mutex<Vec<Captured>>, name: &str) -> Vec<Captured> {
    let captured = captured.lock().unwrap();
    captured
        .iter()
        .filter(|captured| captured.name == name)
        .cloned()
        .collect()
}

/// Keeps `tracing-core` out of its single-dispatcher mode so concurrent tests
/// without a subscriber do not cache `never` for callsites a capturing test needs.
static SECOND_DISPATCHER: std::sync::LazyLock<tracing::Dispatch> = std::sync::LazyLock::new(|| {
    tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default())
});

#[expect(
    clippy::disallowed_methods,
    reason = "the wrapper that keeps the second dispatcher"
)]
pub(crate) fn set_default_subscriber(
    subscriber: impl tracing::Subscriber + Send + Sync + 'static,
) -> DefaultGuard {
    std::sync::LazyLock::force(&SECOND_DISPATCHER);
    tracing::subscriber::set_default(subscriber)
}

pub(crate) fn capture_telemetry() -> (CapturedTelemetry, DefaultGuard) {
    let telemetry = CapturedTelemetry::default();
    let subscriber = tracing_subscriber::registry().with(telemetry.clone());
    (telemetry, set_default_subscriber(subscriber))
}

/// `capture_telemetry` of WARN and above, for a test that runs too many
/// sessions to keep their DEBUG events.
pub(crate) fn capture_warnings() -> (CapturedTelemetry, DefaultGuard) {
    let telemetry = CapturedTelemetry::default();
    let layer = telemetry.clone().with_filter(LevelFilter::WARN);
    let subscriber = tracing_subscriber::registry().with(layer);
    (telemetry, set_default_subscriber(subscriber))
}

#[derive(Default)]
struct FieldMap(HashMap<String, String>);

impl Visit for FieldMap {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0
            .insert(field.name().to_string(), format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_string(), value.to_string());
    }
}

impl<S> Layer<S> for CapturedTelemetry
where
    S: tracing::Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut fields = FieldMap::default();
        attrs.record(&mut fields);
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(fields);
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id)
            && let Some(fields) = span.extensions_mut().get_mut::<FieldMap>()
        {
            values.record(fields);
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let mut fields = FieldMap::default();
        event.record(&mut fields);
        let name = fields.0.remove("message").unwrap_or_default();
        self.events.lock().unwrap().push(Captured {
            name,
            fields: fields.0,
            span: ctx.event_span(event).map(|span| span.name().to_string()),
            level: Some(*event.metadata().level()),
        });
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else {
            return;
        };
        let fields = span
            .extensions_mut()
            .remove::<FieldMap>()
            .unwrap_or_default();
        self.closed_spans.lock().unwrap().push(Captured {
            name: span.name().to_string(),
            fields: fields.0,
            span: None,
            level: None,
        });
    }
}

thread_local! {
    static PROVIDES_TRACE_CONTEXT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn test_trace_context_provider() -> Option<String> {
    PROVIDES_TRACE_CONTEXT
        .get()
        .then(|| TEST_TRACEPARENT.to_string())
}

pub(crate) fn provide_trace_context() {
    crate::set_trace_context_provider(test_trace_context_provider);
    PROVIDES_TRACE_CONTEXT.set(true);
}

thread_local! {
    pub(crate) static SERVER_DECLARES_TRACE_CONTEXT: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

pub(crate) fn without_trace_context_declaration() {
    SERVER_DECLARES_TRACE_CONTEXT.set(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_certificate_directory_is_removed_with_the_thread_that_asked_for_it() {
        // Arrange
        let test_thread = std::thread::spawn(|| self_signed_server_config("removed-cert-dir"));

        // Act
        let config = test_thread.join().unwrap();

        // Assert
        assert!(!Path::new(&config.cert_path).parent().unwrap().exists());
    }
}
