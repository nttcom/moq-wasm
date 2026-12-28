mod relay_refusals;

use std::{
    io,
    pin::pin,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use app_registry::{STREAM_KEY_ID_PREFIX, is_stream_key_id};
use bytes::Bytes;
use futures::{FutureExt, Stream, StreamExt};
use mediapack::{Timestamp, mpegts};
use srt_protocol::settings::KeySettings;
use srt_tokio::{
    ConnectionRequest, SrtIncoming, SrtListener,
    access::{RejectReason, ServerRejectReason},
    options::{ByteCount, KeySize},
};
use tokio::{sync::Semaphore, task, time::timeout};

use self::relay_refusals::RelayRefusals;
use crate::{
    listen::{
        credential::{Admission, Credential, KeySecret, Refusal},
        ingest_publisher::{IngestOptions, IngestPublisher},
        namespace::split_namespace,
        wall_clock,
    },
    relay_target::PublishError,
};

const DEFAULT_NAMESPACE: &str = "anon/srt/live";
/// A keyframe arrives as a burst of several hundred kilobytes in a few
/// milliseconds; srt-tokio's default 64 KiB socket buffer overflows whenever
/// the reader is not scheduled at once.
const UDP_RECEIVE_BUFFER: ByteCount = ByteCount(4 * 1024 * 1024);
const ACCESS_CONTROL_PREFIX: &str = "#!::";
/// As many packets as RTP queues: about 1.8 s of a 6 Mbps stream.
const MAX_BACKLOG_PACKETS: usize = 1_024;
const RELAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// srt-tokio waits forever on a caller it can neither accept nor reject, such
/// as one whose conclusion has no HSREQ extension.
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);
/// SRT's keepalives hold a caller that sends no data connected forever.
const IDLE_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn run_srt_listener(
    addr: String,
    options: IngestOptions,
    connections: Arc<Semaphore>,
) -> Result<()> {
    let (_listener, incoming) = SrtListener::builder()
        .set(|options| options.connect.udp_recv_buffer_size = UDP_RECEIVE_BUFFER)
        .bind(addr.as_str())
        .await
        .with_context(|| format!("bind SRT listener on {addr}"))?;
    tracing::info!(listen_address = %addr, "SRT listener started");
    serve(incoming, options, connections).await
}

/// Fails once srt-tokio's listener task ends, so that the process exits
/// instead of staying up without SRT.
async fn serve(
    mut incoming: SrtIncoming,
    options: IngestOptions,
    connections: Arc<Semaphore>,
) -> Result<()> {
    let refusals = RelayRefusals::default();
    while let Some(request) = incoming.incoming().next().await {
        task::spawn(handle_request(
            request,
            options.clone(),
            refusals.clone(),
            connections.clone(),
        ));
    }
    bail!("the SRT listener stopped accepting callers")
}

async fn handle_request(
    request: ConnectionRequest,
    options: IngestOptions,
    refusals: RelayRefusals,
    connections: Arc<Semaphore>,
) {
    let stream_id = request
        .stream_id()
        .map(ToString::to_string)
        .unwrap_or_default();
    let stream = StreamRequest::parse(Some(&stream_id));
    let remote = request.remote();
    let stream_key_id = stream.credential.stream_key_id().map(str::to_owned);
    let Ok(_permit) = connections.try_acquire_owned() else {
        tracing::warn!(remote_address = %remote, "SRT publisher refused: too many connections");
        reject(request, ServerRejectReason::Overload).await;
        return;
    };
    if refusals.holds(&stream_id) {
        tracing::debug!(remote_address = %remote, stream_key_id, "SRT publisher rejected: the relay refused its stream ID moments ago");
        reject(request, ServerRejectReason::Unauthorized).await;
        return;
    }
    let admission = match stream
        .credential
        .admit(stream.namespace, &options.stream_keys)
        .await
    {
        Ok(admission) => admission,
        Err(refusal) => {
            tracing::warn!(remote_address = %remote, stream_key_id, error = %refusal, "SRT publisher refused");
            let reason = match refusal {
                Refusal::Unavailable(_) => ServerRejectReason::Down,
                _ => ServerRejectReason::Unauthorized,
            };
            reject(request, reason).await;
            return;
        }
    };
    if let Err(error) = publish(request, &options, admission, stream_key_id.as_deref()).await {
        if let PublishError::Refused(_) = error {
            refusals.hold(&stream_id);
        }
        tracing::warn!(remote_address = %remote, error = %format!("{error:#}"), "SRT publisher failed");
    }
}

async fn reject(request: ConnectionRequest, reason: ServerRejectReason) {
    let remote = request.remote();
    if let Err(error) = request.reject(RejectReason::Server(reason)).await {
        tracing::debug!(remote_address = %remote, %error, "SRT rejection not sent");
    }
}

async fn publish(
    request: ConnectionRequest,
    options: &IngestOptions,
    admission: Admission,
    stream_key_id: Option<&str>,
) -> Result<(), PublishError> {
    let remote = request.remote();
    let namespace_path = admission.namespace.join("/");
    let label = format!("srt {remote} {namespace_path}");
    let (key_settings, handshake_failure) = match admission.passphrase {
        None => (None, "SRT handshake failed"),
        Some(passphrase) => (
            Some(KeySettings {
                key_size: KeySize::Unspecified,
                passphrase: passphrase
                    .try_into()
                    .context("the stream key secret is not an SRT passphrase")?,
            }),
            "SRT handshake failed: the caller must encrypt with the stream key secret as its passphrase",
        ),
    };
    let mut socket = timeout(ACCEPT_TIMEOUT, request.accept(key_settings))
        .await
        .context(handshake_failure)?
        .context(handshake_failure)?;
    let publisher = options.publisher(label, admission.namespace, admission.token);
    let (mut publisher, backlog) = receive_until_ready(&mut socket, publisher).await?;
    tracing::info!(remote_address = %remote, track_namespace = %namespace_path, stream_key_id, "SRT publisher connected");
    let mut demuxer = mpegts::Demuxer::new();
    let mut packets = 0_u64;
    let mut discontinuities = 0_u64;
    let mut push = |data: Bytes, arrived_at: Timestamp| -> Result<()> {
        packets += 1;
        for event in demuxer.push(&data)? {
            publisher.push_arrived(event, arrived_at)?;
        }
        if demuxer.discontinuities() > discontinuities {
            discontinuities = demuxer.discontinuities();
            tracing::warn!(
                discontinuity_count = discontinuities,
                "transport stream lost packets; frames are dropped until the next keyframe"
            );
        }
        Ok(())
    };
    for (data, arrived_at) in backlog {
        push(data, arrived_at)?;
    }
    while let Some(data) = next_data(&mut socket).await? {
        push(data, wall_clock())?;
    }
    for event in demuxer.finish()? {
        publisher.push(event)?;
    }
    let statistics = socket.statistics().next().now_or_never().flatten();
    tracing::info!(
        remote_address = %remote,
        packet_count = packets,
        discontinuity_count = discontinuities,
        rx_loss = statistics.as_ref().map_or(0, |stats| stats.rx_loss_data),
        rx_dropped = statistics.as_ref().map_or(0, |stats| stats.rx_dropped_data),
        rx_retransmit = statistics.as_ref().map_or(0, |stats| stats.rx_retransmit_data),
        "SRT stream ended"
    );
    Ok(())
}

/// `None` once the caller ends its stream.
async fn next_data<S>(socket: &mut S) -> Result<Option<Bytes>>
where
    S: Stream<Item = io::Result<(Instant, Bytes)>> + Unpin,
{
    let packet = timeout(IDLE_TIMEOUT, socket.next())
        .await
        .context("the SRT caller stopped sending")?;
    let packet = packet.transpose().context("receive from the SRT caller")?;
    Ok(packet.map(|(_, data)| data))
}

/// Stamps each packet on receipt so that the backlog keeps its arrival times
/// (see "Non-blocking startup" in the architecture document). A full backlog
/// fails the stream instead of dropping packets: the demuxer rejects a stream
/// that starts mid-PES, and pausing reads would stall srt-tokio's listener
/// for every caller.
async fn receive_until_ready<S>(
    socket: &mut S,
    publisher: impl Future<Output = Result<IngestPublisher, PublishError>>,
) -> Result<(IngestPublisher, Vec<(Bytes, Timestamp)>), PublishError>
where
    S: Stream<Item = io::Result<(Instant, Bytes)>> + Unpin,
{
    let mut publisher = pin!(timeout(RELAY_CONNECT_TIMEOUT, publisher));
    let mut backlog = Vec::new();
    loop {
        tokio::select! {
            publisher = &mut publisher => {
                let publisher = publisher.context("the relay session did not open in time")??;
                return Ok((publisher, backlog));
            }
            packet = socket.next() => match packet {
                Some(_) if backlog.len() == MAX_BACKLOG_PACKETS => {
                    return Err(PublishError::Failed(anyhow!(
                        "{MAX_BACKLOG_PACKETS} packets arrived before the relay session opened"
                    )));
                }
                Some(packet) => {
                    let (_, data) = packet.context("receive from the SRT caller")?;
                    backlog.push((data, wall_clock()));
                }
                None => {
                    return Err(PublishError::Failed(anyhow!(
                        "the SRT caller left before the relay session opened"
                    )));
                }
            },
        }
    }
}

#[derive(Debug, PartialEq)]
struct StreamRequest {
    namespace: Vec<String>,
    credential: Credential,
}

impl StreamRequest {
    fn parse(stream_id: Option<&str>) -> Self {
        let (resource, token, user) = match stream_id {
            Some(control) if control.starts_with(ACCESS_CONTROL_PREFIX) => {
                let fields: Vec<&str> = control[ACCESS_CONTROL_PREFIX.len()..].split(',').collect();
                let value = |key: &str| fields.iter().find_map(|field| field.strip_prefix(key));
                (value("r="), value("s="), value("u="))
            }
            Some(plain) => (Some(plain), None, None),
            None => (None, None, None),
        };
        let namespace = resource
            .map(split_namespace)
            .filter(|parts| !parts.is_empty())
            .unwrap_or_else(|| split_namespace(DEFAULT_NAMESPACE));
        let key_id = user.filter(|user| user.starts_with(STREAM_KEY_ID_PREFIX));
        let credential = match (key_id, token.filter(|token| !token.is_empty())) {
            (Some(key_id), _) if is_stream_key_id(key_id) => Credential::StreamKey {
                key_id: key_id.to_string(),
                secret: KeySecret::Passphrase,
            },
            (Some(_), _) => Credential::MalformedStreamKey,
            (None, Some(token)) => Credential::Token(token.to_string()),
            (None, None) => Credential::None,
        };
        Self {
            namespace,
            credential,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, time::Duration};

    use auth_token::{decode_unverified_claims, verify_signature};
    use futures::{SinkExt, stream};
    use moqt::{RequestErrorCode, TerminationErrorCode};
    use srt_protocol::{
        options::{PacketCount, PacketSize},
        packet::{
            ControlPacket, ControlTypes, HandshakeControlInfo, HandshakeVsInfo, HsV5Info, Packet,
            SeqNumber, ShakeType, SocketId, SocketType, TimeStamp,
        },
    };
    use srt_tokio::SrtSocket;
    use tokio::{net::UdpSocket, time::timeout};

    use super::*;
    use crate::{
        listen::test_options,
        relay_target::SessionToken,
        test_support::{
            CapturedLogs, KEY_ID, KEY_NAMESPACE, KEY_SECRET, Refuse, RefusingRelay, TEST_TIMEOUT,
            TestRelay, keyed_registry, token_values,
        },
    };

    const UNKEYED_STREAM_ID: &str = "#!::r=anon/x,m=publish";

    async fn listen(options: IngestOptions) -> SocketAddr {
        listen_limited(options, Arc::new(Semaphore::new(Semaphore::MAX_PERMITS))).await
    }

    async fn listen_limited(options: IngestOptions, connections: Arc<Semaphore>) -> SocketAddr {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let (listener, incoming) = SrtListener::builder()
            .socket(socket)
            .bind(address)
            .await
            .unwrap();
        tokio::spawn(async move {
            let _listener = listener;
            let _ = serve(incoming, options, connections).await;
        });
        address
    }

    async fn call(
        address: SocketAddr,
        stream_id: &str,
        encryption: Option<(u16, &str)>,
    ) -> io::Result<SrtSocket> {
        let builder = match encryption {
            Some((key_size, passphrase)) => SrtSocket::builder().encryption(key_size, passphrase),
            None => SrtSocket::builder(),
        };
        timeout(TEST_TIMEOUT, builder.call(address, Some(stream_id)))
            .await
            .expect("the listener answers")
    }

    fn keyed_stream_id() -> String {
        format!("#!::u={KEY_ID},m=publish")
    }

    async fn dropped_by_the_gateway(mut socket: SrtSocket) {
        while let Some(Ok(_)) = timeout(TEST_TIMEOUT, socket.next())
            .await
            .expect("the gateway drops the caller")
        {}
    }

    /// A caller that answers the cookie with a conclusion that has no HSREQ
    /// extension, which srt-tokio neither accepts nor rejects.
    async fn conclude_without_hsreq(address: SocketAddr) -> UdpSocket {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let induction = HandshakeControlInfo {
            init_seq_num: SeqNumber::new_truncate(0),
            max_packet_size: PacketSize(1500),
            max_flow_size: PacketCount(8192),
            shake_type: ShakeType::Induction,
            socket_id: SocketId(1),
            syn_cookie: 0,
            peer_addr: address.ip(),
            info: HandshakeVsInfo::V4(SocketType::Datagram),
        };
        send_handshake(&socket, address, induction.clone()).await;
        let mut buffer = [0; 1500];
        let length = timeout(TEST_TIMEOUT, socket.recv(&mut buffer))
            .await
            .expect("the listener answers the induction")
            .unwrap();
        let Ok(Packet::Control(ControlPacket {
            control_type: ControlTypes::Handshake(response),
            ..
        })) = Packet::parse(&mut &buffer[..length], false)
        else {
            panic!("the induction is answered with a handshake");
        };
        let conclusion = HandshakeControlInfo {
            shake_type: ShakeType::Conclusion,
            syn_cookie: response.syn_cookie,
            info: HandshakeVsInfo::V5(HsV5Info::default()),
            ..induction
        };
        send_handshake(&socket, address, conclusion).await;
        socket
    }

    async fn send_handshake(socket: &UdpSocket, to: SocketAddr, handshake: HandshakeControlInfo) {
        let mut bytes = Vec::new();
        Packet::Control(ControlPacket {
            timestamp: TimeStamp::from_micros(0),
            dest_sockid: SocketId(0),
            control_type: ControlTypes::Handshake(handshake),
        })
        .serialize(&mut bytes);
        socket.send_to(&bytes, to).await.unwrap();
    }

    #[tokio::test]
    async fn a_caller_that_never_completes_the_handshake_is_given_up() {
        // Arrange
        let (logs, _capture) = CapturedLogs::start();
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let (_listener, mut incoming) = SrtListener::builder()
            .socket(socket)
            .bind(address)
            .await
            .unwrap();
        let _caller = conclude_without_hsreq(address).await;
        let request = timeout(TEST_TIMEOUT, incoming.incoming().next())
            .await
            .expect("the listener asks for the access decision")
            .unwrap();

        // Act: the clock advances on its own once nothing else can happen
        tokio::time::pause();
        let handled = timeout(
            ACCEPT_TIMEOUT * 2,
            handle_request(
                request,
                test_options(None),
                RelayRefusals::default(),
                Arc::new(Semaphore::new(1)),
            ),
        )
        .await;

        // Assert
        assert!(handled.is_ok(), "the caller is still waited for");
        let output = logs.text();
        assert!(output.contains("SRT handshake failed"), "{output}");
    }

    #[tokio::test]
    async fn a_caller_encrypting_with_the_key_secret_publishes_with_a_token_of_its_app() {
        // Arrange
        let mut relay = TestRelay::spawn("srt-stream-key");
        let (_registry, stream_keys) = keyed_registry("app-secret");
        let address = listen(IngestOptions {
            stream_keys,
            ..test_options(Some(relay.target()))
        })
        .await;

        // Act
        let socket = call(address, &keyed_stream_id(), Some((16, KEY_SECRET))).await;
        let tokens = timeout(TEST_TIMEOUT, &mut relay.authorization_tokens)
            .await
            .unwrap()
            .unwrap();

        // Assert
        assert!(socket.is_ok(), "{:?}", socket.err());
        let [token] = token_values(&tokens)[..] else {
            panic!("CLIENT_SETUP carries one token");
        };
        let token = std::str::from_utf8(token).unwrap();
        verify_signature(token, "app-secret").unwrap();
        let claims = decode_unverified_claims(token).unwrap();
        assert_eq!(claims.app_id, "app-1");
        assert_eq!(claims.publish.as_deref(), Some(KEY_NAMESPACE));
    }

    #[tokio::test]
    async fn a_caller_is_accepted_with_any_key_size() {
        // Arrange
        let (_registry, stream_keys) = keyed_registry("app-secret");
        let address = listen(IngestOptions {
            stream_keys,
            ..test_options(None)
        })
        .await;

        // Act / Assert: 0 leaves the size to the defaults, AES-128
        for key_size in [0, 16, 24, 32] {
            let socket = call(address, &keyed_stream_id(), Some((key_size, KEY_SECRET))).await;
            assert!(socket.is_ok(), "{key_size}: {:?}", socket.err());
        }
    }

    #[tokio::test]
    async fn a_caller_without_the_key_secret_is_refused() {
        // Arrange
        let (_registry, stream_keys) = keyed_registry("app-secret");
        let address = listen(IngestOptions {
            stream_keys,
            ..test_options(None)
        })
        .await;
        let unknown_key = "#!::u=sk_ffffffffffffffffffffffffffffffff,m=publish";

        // Act
        let wrong_passphrase =
            call(address, &keyed_stream_id(), Some((16, "wrong-passphrase"))).await;
        let unencrypted = call(address, &keyed_stream_id(), None).await;
        let unknown = call(address, unknown_key, Some((16, KEY_SECRET))).await;

        // Assert
        assert!(wrong_passphrase.is_err());
        assert!(unencrypted.is_err());
        assert!(unknown.is_err());
    }

    #[test]
    fn parses_srt_access_control_resource() {
        // Act
        let stream = StreamRequest::parse(Some("#!::r=live/camera-1,m=publish"));

        // Assert
        assert_eq!(
            stream,
            StreamRequest {
                namespace: vec!["live".into(), "camera-1".into()],
                credential: Credential::None,
            }
        );
    }

    #[test]
    fn takes_the_token_from_the_session_key() {
        // Act
        let stream = StreamRequest::parse(Some("#!::r=temp-a/live,m=publish,s=jwt.payload.sig"));

        // Assert
        assert_eq!(stream.namespace, ["temp-a", "live"]);
        assert_eq!(
            stream.credential,
            Credential::Token("jwt.payload.sig".to_string())
        );
    }

    #[test]
    fn accepts_plain_stream_id() {
        // Act
        let stream = StreamRequest::parse(Some("live/camera-2"));

        // Assert
        assert_eq!(stream.namespace, ["live", "camera-2"]);
        assert_eq!(stream.credential, Credential::None);
    }

    #[test]
    fn falls_back_when_stream_id_is_missing_or_empty() {
        // Act / Assert
        for stream_id in [None, Some(""), Some("#!::m=publish"), Some("#!::r=,s=")] {
            assert_eq!(
                StreamRequest::parse(stream_id),
                StreamRequest {
                    namespace: vec!["anon".into(), "srt".into(), "live".into()],
                    credential: Credential::None,
                },
                "{stream_id:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_caller_the_handshake_refuses_opens_no_relay_session() {
        // Arrange
        let mut relay = TestRelay::spawn("srt-refused-handshake");
        let (_registry, stream_keys) = keyed_registry("app-secret");
        let address = listen(IngestOptions {
            stream_keys,
            ..test_options(Some(relay.target()))
        })
        .await;

        // Act
        let wrong_passphrase =
            call(address, &keyed_stream_id(), Some((16, "wrong-passphrase"))).await;
        let encrypting_without_key =
            call(address, "#!::r=anon/x,m=publish", Some((16, KEY_SECRET))).await;
        let session = timeout(Duration::from_millis(500), &mut relay.authorization_tokens).await;

        // Assert
        assert!(wrong_passphrase.is_err());
        assert!(encrypting_without_key.is_err());
        assert!(session.is_err(), "the relay saw a CLIENT_SETUP");
    }

    /// Publishes `UNKEYED_STREAM_ID` once and waits until the gateway drops
    /// the caller the relay turned away.
    async fn turned_away_once(address: SocketAddr, relay: &mut RefusingRelay) {
        let caller = call(address, UNKEYED_STREAM_ID, None).await.unwrap();
        dropped_by_the_gateway(caller).await;
        let setup = timeout(TEST_TIMEOUT, relay.client_setups.recv()).await;
        assert!(
            matches!(setup, Ok(Some(()))),
            "the caller never reached the relay"
        );
    }

    #[tokio::test]
    async fn a_stream_id_the_relay_refused_is_rejected_before_the_handshake() {
        for (name, refuse) in [
            (
                "srt-refused-token",
                Refuse::ClientSetup(TerminationErrorCode::Unauthorized),
            ),
            (
                "srt-refused-namespace",
                Refuse::PublishNamespace(RequestErrorCode::Unauthorized),
            ),
        ] {
            // Arrange
            let mut relay = RefusingRelay::spawn(name, refuse);
            let address = listen(test_options(Some(relay.target()))).await;
            turned_away_once(address, &mut relay).await;

            // Act
            let retry = call(address, UNKEYED_STREAM_ID, None).await;
            let retry_setup = timeout(Duration::from_millis(500), relay.client_setups.recv()).await;
            let other = call(address, "#!::r=anon/y,m=publish", None).await;
            let other_setup = timeout(TEST_TIMEOUT, relay.client_setups.recv()).await;

            // Assert
            assert!(retry.is_err(), "{name}: the retry was accepted");
            assert!(retry_setup.is_err(), "{name}: the retry reached the relay");
            assert!(other.is_ok(), "{name}: {:?}", other.err());
            assert!(
                matches!(other_setup, Ok(Some(()))),
                "{name}: another stream ID did not reach the relay"
            );
        }
    }

    #[tokio::test]
    async fn a_relay_failure_that_refuses_no_credential_holds_no_stream_id() {
        for (name, refuse) in [
            (
                "srt-setup-internal-error",
                Refuse::ClientSetup(TerminationErrorCode::InternalError),
            ),
            (
                "srt-namespace-internal-error",
                Refuse::PublishNamespace(RequestErrorCode::InternalError),
            ),
            (
                "srt-namespace-timeout",
                Refuse::PublishNamespace(RequestErrorCode::Timeout),
            ),
        ] {
            // Arrange
            let mut relay = RefusingRelay::spawn(name, refuse);
            let address = listen(test_options(Some(relay.target()))).await;
            turned_away_once(address, &mut relay).await;

            // Act
            let retry = call(address, UNKEYED_STREAM_ID, None).await;
            let retry_setup = timeout(TEST_TIMEOUT, relay.client_setups.recv()).await;

            // Assert
            assert!(retry.is_ok(), "{name}: {:?}", retry.err());
            assert!(
                matches!(retry_setup, Ok(Some(()))),
                "{name}: the retry did not reach the relay"
            );
        }
    }

    #[tokio::test]
    async fn a_caller_is_accepted_again_after_the_relay_refused_its_connection() {
        // Arrange
        let relay = RefusingRelay::spawn("srt-relay-down", Refuse::Connections);
        let address = listen(test_options(Some(relay.target()))).await;
        let first = call(address, UNKEYED_STREAM_ID, None).await.unwrap();
        dropped_by_the_gateway(first).await;

        // Act
        let retry = call(address, UNKEYED_STREAM_ID, None).await;

        // Assert
        assert!(retry.is_ok(), "{:?}", retry.err());
    }

    #[tokio::test]
    async fn packets_received_while_the_relay_session_opens_are_kept() {
        // Arrange
        let packets = ["first", "second"].map(|data| Ok((Instant::now(), Bytes::from(data))));
        let mut socket = stream::iter(packets).chain(stream::pending());
        let options = test_options(None);
        let publisher = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            options
                .publisher(String::new(), Vec::new(), SessionToken::Default)
                .await
        };

        // Act
        let (_, backlog) = receive_until_ready(&mut socket, publisher).await.unwrap();

        // Assert
        let data: Vec<_> = backlog.iter().map(|(data, _)| data.as_ref()).collect();
        assert_eq!(data, [b"first".as_slice(), b"second"]);
    }

    #[tokio::test]
    async fn a_caller_that_leaves_before_the_relay_session_opens_ends_the_stream() {
        // Arrange
        let mut socket = stream::empty::<io::Result<(Instant, Bytes)>>();
        let publisher = std::future::pending::<Result<IngestPublisher, PublishError>>();

        // Act
        let result = receive_until_ready(&mut socket, publisher).await;

        // Assert
        assert!(result.is_err());
    }

    #[test]
    fn a_user_that_is_a_key_id_selects_a_stream_key() {
        // Act / Assert
        assert_eq!(
            StreamRequest::parse(Some(&format!("#!::u={KEY_ID},m=publish,r=anon/x,s=jwt")))
                .credential,
            Credential::StreamKey {
                key_id: KEY_ID.to_string(),
                secret: KeySecret::Passphrase,
            }
        );
        assert_eq!(
            StreamRequest::parse(Some("#!::u=alice,r=anon/x,m=publish")).credential,
            Credential::None
        );
    }

    #[test]
    fn a_user_starting_with_sk_but_no_key_id_is_a_malformed_stream_key() {
        // Arrange: an RTMP key pasted into `u`, and a truncated key ID
        let stream_ids = [
            format!("#!::u={KEY_ID}.{KEY_SECRET},m=publish"),
            "#!::u=sk_0123,m=publish,s=jwt".to_string(),
        ];

        // Act / Assert
        for stream_id in stream_ids {
            assert_eq!(
                StreamRequest::parse(Some(&stream_id)).credential,
                Credential::MalformedStreamKey,
                "{stream_id}"
            );
        }
    }

    #[tokio::test]
    async fn a_malformed_stream_key_is_refused_without_logging_it() {
        // Arrange
        let (logs, _capture) = CapturedLogs::start();
        let (_registry, stream_keys) = keyed_registry("app-secret");
        let address = listen(IngestOptions {
            stream_keys,
            ..test_options(None)
        })
        .await;
        let pasted_rtmp_key = format!("#!::u={KEY_ID}.{KEY_SECRET},m=publish");

        // Act
        let socket = call(address, &pasted_rtmp_key, Some((16, KEY_SECRET))).await;

        // Assert
        assert!(socket.is_err());
        let output = logs.text();
        assert!(output.contains("SRT publisher refused"), "{output}");
        assert!(!output.contains(KEY_SECRET), "{output}");
    }

    #[tokio::test]
    async fn a_caller_with_a_wrong_passphrase_is_never_logged_as_connected() {
        // Arrange
        let (logs, _capture) = CapturedLogs::start();
        let (_registry, stream_keys) = keyed_registry("app-secret");
        let address = listen(IngestOptions {
            stream_keys,
            ..test_options(None)
        })
        .await;

        // Act
        let wrong = call(address, &keyed_stream_id(), Some((16, "wrong-passphrase"))).await;
        let right = call(address, &keyed_stream_id(), Some((16, KEY_SECRET))).await;
        let connected = async {
            while !logs.text().contains("SRT publisher connected") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        timeout(TEST_TIMEOUT, connected).await.unwrap();

        // Assert
        assert!(wrong.is_err());
        assert!(right.is_ok());
        let output = logs.text();
        assert_eq!(
            output.matches("SRT publisher connected").count(),
            1,
            "{output}"
        );
    }

    #[tokio::test]
    async fn an_encrypting_caller_without_a_stream_key_is_refused_and_later_callers_connect() {
        // Arrange
        let address = listen(test_options(None)).await;
        let unkeyed_stream_id = "#!::r=anon/x,m=publish";

        // Act
        let encrypting = call(address, unkeyed_stream_id, Some((16, KEY_SECRET))).await;
        let plain = call(address, unkeyed_stream_id, None).await;

        // Assert
        assert!(encrypting.is_err());
        assert!(plain.is_ok(), "{:?}", plain.err());
    }

    #[tokio::test]
    async fn the_listener_fails_once_srt_tokio_stops_accepting_callers() {
        // Arrange
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let (mut listener, incoming) = SrtListener::builder()
            .socket(socket)
            .bind(address)
            .await
            .unwrap();
        listener.close().await;

        // Act
        let result = timeout(
            TEST_TIMEOUT,
            serve(incoming, test_options(None), Arc::new(Semaphore::new(1))),
        )
        .await;

        // Assert
        assert!(result.expect("serve returns").is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_backlog_full_before_the_relay_session_opens_ends_the_stream() {
        // Arrange
        let packets = |count: usize| {
            stream::iter((0..count).map(|_| Ok((Instant::now(), Bytes::from_static(b"ts")))))
                .chain(stream::pending())
        };
        let mut full = packets(MAX_BACKLOG_PACKETS);
        let mut overflowing = packets(MAX_BACKLOG_PACKETS + 1);
        let publisher = || std::future::pending::<Result<IngestPublisher, PublishError>>();

        // Act
        let waiting = timeout(
            Duration::from_secs(1),
            receive_until_ready(&mut full, publisher()),
        )
        .await;
        let overflowed = timeout(
            Duration::from_secs(1),
            receive_until_ready(&mut overflowing, publisher()),
        )
        .await;

        // Assert
        assert!(waiting.is_err(), "a full backlog still waits");
        assert!(overflowed.expect("the overflow ends the wait").is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_relay_session_that_does_not_open_in_time_ends_the_stream() {
        // Arrange
        let mut socket = stream::pending::<io::Result<(Instant, Bytes)>>();
        let publisher = std::future::pending::<Result<IngestPublisher, PublishError>>();
        let started = tokio::time::Instant::now();

        // Act
        let result = receive_until_ready(&mut socket, publisher).await;

        // Assert
        assert!(result.is_err());
        assert!(started.elapsed() >= RELAY_CONNECT_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_connected_caller_that_stops_sending_is_given_up() {
        // Arrange
        let packet = Ok((Instant::now(), Bytes::from_static(b"ts")));
        let mut socket = stream::iter([packet]).chain(stream::pending());
        let started = tokio::time::Instant::now();

        // Act
        let sent = next_data(&mut socket).await;
        let idle = timeout(IDLE_TIMEOUT * 2, next_data(&mut socket)).await;

        // Assert
        assert_eq!(sent.unwrap().as_deref(), Some(b"ts".as_slice()));
        assert!(idle.expect("the caller is still waited for").is_err());
        assert_eq!(started.elapsed(), IDLE_TIMEOUT);
    }

    #[tokio::test]
    async fn a_caller_over_the_limit_is_rejected_until_one_ends() {
        // Arrange
        let (logs, _capture) = CapturedLogs::start();
        let connections = Arc::new(Semaphore::new(1));
        let address = listen_limited(test_options(None), connections.clone()).await;
        let mut first = call(address, UNKEYED_STREAM_ID, None).await.unwrap();

        // Act
        let second = call(address, UNKEYED_STREAM_ID, None).await;
        first.close().await.unwrap();
        let ended = timeout(TEST_TIMEOUT, connections.acquire()).await;
        drop(ended.expect("the first caller ends").unwrap());
        let third = call(address, UNKEYED_STREAM_ID, None).await;

        // Assert
        assert!(second.is_err(), "the second caller was accepted");
        assert!(third.is_ok(), "{:?}", third.err());
        let output = logs.text();
        assert!(output.contains("too many connections"), "{output}");
    }
}
