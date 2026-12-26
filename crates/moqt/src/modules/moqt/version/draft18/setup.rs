use std::{future::poll_fn, task::Poll};

use bytes::Bytes;
use tokio::io::ReadBuf;

use super::{
    ControlChannel, Revision,
    codec::{CloseCode, get_vi64},
    error_codes,
    message_stream::{MessageDecoder, MessageReceiver},
    messages::{Message, SETUP, SetupMessage, encode_setup},
    objects::is_data_stream_type,
};
use crate::modules::moqt::version::{
    IMPLEMENTATION,
    setup_uri::{check_client_setup, check_server_setup},
};
use crate::modules::{
    moqt::{
        control_plane::{
            constants::TerminationErrorCode,
            control_messages::messages::parameters::authorization_token::AuthorizationToken,
            error_codes::DataStreamResetCode,
        },
        data_plane::stream::{stream_receiver::StreamReceiveError, stream_sender::StreamSender},
        domains::session_creator::close_setup,
    },
    telemetry::{current_traceparent, server_declares_trace_context},
    transport::{
        connect_target::ConnectTarget,
        read_error::ReadError,
        transport_connection::{BoxedConnection, BoxedReceiveStream},
        transport_receive_stream::TransportReceiveStream,
    },
};

/// Object streams held until the session is set up; one more is stopped.
const MAX_EARLY_STREAMS: usize = 100;

/// A stream whose first bytes were read, giving them again before the rest.
#[derive(Debug)]
struct ReplayedStream {
    read: Bytes,
    stream: BoxedReceiveStream,
}

impl TransportReceiveStream for ReplayedStream {
    fn poll_read(
        &mut self,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<Result<(), ReadError>> {
        if self.read.is_empty() {
            return self.stream.poll_read(cx, buf);
        }
        let length = buf.remaining().min(self.read.len());
        buf.put_slice(&self.read.split_to(length));
        Poll::Ready(Ok(()))
    }

    fn stop(&mut self, error_code: u64) {
        self.stream.stop(error_code);
    }
}

/// Reads `stream` until its type is known, `None` when it ends before that,
/// and returns it with nothing consumed.
async fn read_stream_type(
    mut stream: BoxedReceiveStream,
) -> Result<(Option<u64>, ReplayedStream), ReadError> {
    let mut head = [0; 9];
    let mut length = 0;
    let stream_type = loop {
        if let Ok(stream_type) = get_vi64(&mut &head[..length]) {
            break Some(stream_type);
        }
        let mut buf = ReadBuf::new(&mut head[length..]);
        poll_fn(|cx| stream.poll_read(cx, &mut buf)).await?;
        let read = buf.filled().len();
        if read == 0 {
            break None;
        }
        length += read;
    };
    let read = Bytes::copy_from_slice(&head[..length]);
    Ok((stream_type, ReplayedStream { read, stream }))
}

/// The peer's control stream, and the Object streams that reached this
/// endpoint ahead of it (§3.3), in the order they were accepted.
async fn accept_control_stream(
    revision: Revision,
    transport_connection: &BoxedConnection,
) -> anyhow::Result<(MessageReceiver, Vec<BoxedReceiveStream>)> {
    let mut early_streams: Vec<BoxedReceiveStream> = Vec::new();
    loop {
        // Accepted and read one at a time: accept_uni is not cancel-safe on the
        // browser transport, so none may be left pending.
        let stream = transport_connection.accept_uni().await?;
        let (stream_type, mut stream) = match read_stream_type(stream).await {
            Ok(typed) => typed,
            Err(ReadError::ConnectionLost) => {
                anyhow::bail!("Connection lost before receiving SETUP.")
            }
            Err(error) => {
                tracing::debug!(%error, "stream ended before its type, ahead of SETUP");
                continue;
            }
        };
        if revision == Revision::Draft23
            && stream_type.is_some_and(|stream_type| {
                stream_type != SETUP && !is_data_stream_type(stream_type)
            })
        {
            // draft-23 §6.4.1
            close_violation(
                revision,
                transport_connection,
                Some(CloseCode::InvalidStreamHeader),
                TerminationErrorCode::ProtocolViolation,
                "unknown stream type",
            )
            .await;
            anyhow::bail!("Protocol violation: unknown stream type before SETUP");
        }
        if !stream_type.is_some_and(is_data_stream_type) {
            let control = MessageReceiver::new(Box::new(stream), MessageDecoder(revision));
            return Ok((control, early_streams));
        }
        if early_streams.len() < MAX_EARLY_STREAMS {
            early_streams.push(Box::new(stream));
        } else {
            stream.stop(error_codes::stream_reset_code_to_wire(
                revision,
                DataStreamResetCode::ExcessiveLoad,
            ));
        }
    }
}

/// Closes the session when the peer's control stream does not give a SETUP.
async fn receive_setup(
    revision: Revision,
    transport_connection: &BoxedConnection,
    peer: &mut MessageReceiver,
) -> anyhow::Result<SetupMessage> {
    let (code, close_code, error) = match peer.receive().await {
        Ok(Some(Message::Setup(setup))) => return Ok(setup),
        Ok(Some(_)) => (
            TerminationErrorCode::ProtocolViolation,
            Some(CloseCode::UnexpectedMessage),
            anyhow::anyhow!("Protocol violation: the control stream does not begin with SETUP"),
        ),
        Err(StreamReceiveError::Closed(ReadError::ConnectionLost)) => {
            anyhow::bail!("Connection lost before receiving SETUP.")
        }
        // Closing a control stream is a violation (draft-18 §3.3, draft-23 §6.3).
        Ok(None) | Err(StreamReceiveError::Closed(_)) => (
            TerminationErrorCode::ProtocolViolation,
            Some(CloseCode::ClosedControlStream),
            anyhow::anyhow!("Stream ended before receiving SETUP."),
        ),
        Err(error) => (
            peer.violation_code()
                .unwrap_or(TerminationErrorCode::ProtocolViolation),
            peer.close_code(),
            anyhow::anyhow!("Stream failed before receiving SETUP: {error}"),
        ),
    };
    close_violation(
        revision,
        transport_connection,
        close_code,
        code,
        "invalid SETUP",
    )
    .await;
    Err(error)
}

async fn close_violation(
    revision: Revision,
    transport_connection: &BoxedConnection,
    close_code: Option<CloseCode>,
    code: TerminationErrorCode,
    reason: &str,
) {
    let code = match close_code {
        Some(close_code) if revision == Revision::Draft23 => close_code as u32,
        _ => revision.version().termination_code(code),
    };
    close_setup(transport_connection, code, reason).await;
}

fn client_setup(
    target: &ConnectTarget,
    authorization_token: Option<&str>,
    max_filter_ranges: u64,
) -> SetupMessage {
    let (authority, path) = target.quic_uri_parts().unzip();
    SetupMessage {
        path,
        authority,
        authorization_tokens: authorization_token
            .map(AuthorizationToken::use_value_utf8)
            .into_iter()
            .collect(),
        implementation: Some(IMPLEMENTATION.to_string()),
        declares_trace_context: true,
        traceparent: current_traceparent(),
        max_request_updates: 0,
        max_filter_ranges,
    }
}

pub(crate) async fn connect(
    revision: Revision,
    transport_connection: &BoxedConnection,
    authorization_token: Option<&str>,
    target: &ConnectTarget,
    max_filter_ranges: u64,
) -> anyhow::Result<(ControlChannel, PeerStreams)> {
    let control = StreamSender::new(transport_connection.open_uni().await?);
    control
        .send(&encode_setup(
            revision,
            &client_setup(target, authorization_token, max_filter_ranges),
        )?)
        .await?;
    let (mut peer, early_streams) = accept_control_stream(revision, transport_connection).await?;
    let setup = receive_setup(revision, transport_connection, &mut peer).await?;
    tracing::debug!(?setup.implementation, "Received SETUP");
    if let Err(violation) = check_server_setup(setup.authority.as_deref(), setup.path.as_deref()) {
        return Err(violation
            .close(transport_connection, revision.version())
            .await);
    }
    let mut channel = ControlChannel::new(revision, control, 0, setup.declares_trace_context);
    channel.max_request_updates = setup.max_request_updates;
    channel.limit_filter_ranges(max_filter_ranges, setup.max_filter_ranges);
    Ok((
        channel,
        PeerStreams {
            control: peer,
            early_streams,
        },
    ))
}

pub(crate) async fn accept(
    revision: Revision,
    transport_connection: &BoxedConnection,
) -> anyhow::Result<ServerHandshake> {
    let (mut peer, early_streams) = accept_control_stream(revision, transport_connection).await?;
    let client_setup = receive_setup(revision, transport_connection, &mut peer).await?;
    tracing::debug!(?client_setup.implementation, "Received SETUP");
    if let Err(violation) = check_client_setup(
        &transport_connection.negotiated_protocol(),
        client_setup.authority.as_deref(),
        client_setup.path.as_deref(),
    ) {
        return Err(violation
            .close(transport_connection, revision.version())
            .await);
    }
    // draft-18 §10.2.2, draft-23 §9.1.4
    if client_setup.authorization_tokens.iter().any(|token| {
        matches!(
            token,
            AuthorizationToken::Delete { .. } | AuthorizationToken::UseAlias { .. }
        )
    }) {
        const REASON: &str = "SETUP token refers to an alias";
        close_violation(
            revision,
            transport_connection,
            Some(CloseCode::RoleViolation),
            TerminationErrorCode::ProtocolViolation,
            REASON,
        )
        .await;
        anyhow::bail!(REASON);
    }
    Ok(ServerHandshake {
        revision,
        client_setup,
        peer: PeerStreams {
            control: peer,
            early_streams,
        },
    })
}

pub(crate) struct ServerHandshake {
    revision: Revision,
    pub(crate) client_setup: SetupMessage,
    peer: PeerStreams,
}

/// The uni streams of the peer that the session setup accepted.
pub(crate) struct PeerStreams {
    pub(crate) control: MessageReceiver,
    /// Object streams that arrived ahead of the control stream, unread.
    pub(crate) early_streams: Vec<BoxedReceiveStream>,
}

impl ServerHandshake {
    pub(crate) fn revision(&self) -> Revision {
        self.revision
    }

    pub(crate) async fn accept(
        self,
        transport_connection: &BoxedConnection,
        max_filter_ranges: u64,
    ) -> anyhow::Result<(ControlChannel, PeerStreams)> {
        let control = StreamSender::new(transport_connection.open_uni().await?);
        let setup = SetupMessage {
            implementation: Some(IMPLEMENTATION.to_string()),
            declares_trace_context: server_declares_trace_context(),
            max_filter_ranges,
            ..SetupMessage::default()
        };
        control.send(&encode_setup(self.revision, &setup)?).await?;
        let mut channel = ControlChannel::new(
            self.revision,
            control,
            1,
            self.client_setup.declares_trace_context,
        );
        channel.max_request_updates = self.client_setup.max_request_updates;
        channel.limit_filter_ranges(max_filter_ranges, self.client_setup.max_filter_ranges);
        Ok((channel, self.peer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::{Bytes, BytesMut};
    use proptest::prelude::*;
    use tracing::Span;

    use crate::modules::moqt::domains::handshake::Handshake;
    use crate::modules::moqt::names::{TrackName, TrackNamespace};
    use crate::modules::moqt::version::{
        self, Version,
        draft18::{
            codec, messages,
            messages::{SETUP, encode_empty_request_ok, frame},
            parameters,
        },
    };
    use crate::modules::test_support::{
        accept_publish, connect_transports_for, data_receiver, next_subgroup,
        scripted_receive_stream::ScriptedReceiveStream, within,
    };
    use crate::object::Subgroup;

    #[test]
    fn a_native_quic_client_states_the_authority_and_path() {
        // Arrange
        let target = ConnectTarget::parse("moqt://relay.example:4443/moq?room=1").unwrap();

        // Act
        let setup = client_setup(&target, Some("jwt"), 0);

        // Assert
        assert_eq!(setup.authority.as_deref(), Some("relay.example:4443"));
        assert_eq!(setup.path.as_deref(), Some("/moq?room=1"));
        assert_eq!(setup.authorization_tokens.len(), 1);
    }

    #[test]
    fn a_web_transport_client_leaves_authority_and_path_to_connect() {
        // Arrange
        let target = ConnectTarget::parse("https://relay.example/moq").unwrap();

        // Act
        let setup = client_setup(&target, None, 0);

        // Assert
        assert_eq!(setup.authority, None);
        assert_eq!(setup.path, None);
    }

    async fn accept_client_setup_with(
        scheme: &str,
        authority: Option<&str>,
        path: Option<&str>,
    ) -> (anyhow::Error, Option<u32>) {
        let (client, server) =
            connect_transports_for("draft18-client-setup-uri", scheme, Version::Draft18).await;
        let control = StreamSender::new(client.open_uni().await.unwrap());
        let setup = SetupMessage {
            authority: authority.map(str::to_string),
            path: path.map(str::to_string),
            ..SetupMessage::default()
        };
        control
            .send(&encode_setup(Revision::Draft18, &setup).unwrap())
            .await
            .unwrap();
        let error = within(accept(Revision::Draft18, &server))
            .await
            .err()
            .expect("the server accepted the SETUP");
        (error, within(client.closed()).await.code)
    }

    #[tokio::test]
    async fn a_draft23_server_closes_on_a_bad_first_message_with_the_code_its_rule_names() {
        // MAX_CONTROL_MESSAGE_SIZE (0x09) of 100 bytes
        let small_size = frame(Revision::Draft23, SETUP, &[0x09, 0x01, 0x64]).unwrap();
        // REQUEST_OK before any SETUP
        let not_setup = encode_empty_request_ok(Revision::Draft23).unwrap();
        // AUTHORIZATION TOKEN (0x03)
        let token = |token: &[u8]| {
            let option = [&[0x03, token.len() as u8][..], token].concat();
            frame(Revision::Draft23, SETUP, &option).unwrap()
        };
        let size = |value: &[u8]| {
            let option = [&[0x09, value.len() as u8][..], value].concat();
            frame(Revision::Draft23, SETUP, &option).unwrap()
        };
        for (rule, first_message, code) in [
            (
                "MAX_CONTROL_MESSAGE_SIZE below 65535, §9.1.8",
                small_size,
                0x301,
            ),
            ("an empty MAX_CONTROL_MESSAGE_SIZE, §8.3", size(&[]), 0x6),
            (
                "a truncated MAX_CONTROL_MESSAGE_SIZE, §8.3",
                size(&[0xC0]),
                0x6,
            ),
            (
                "an over-long MAX_CONTROL_MESSAGE_SIZE, §8.3",
                size(&[0xC0, 0xFF, 0xFF, 0x00]),
                0x6,
            ),
            (
                "an unknown stream type, §6.4.1",
                BytesMut::from(&[0x60, 0x00, 0x00][..]),
                0x200,
            ),
            // Its Message Type is no stream type: only SETUP starts a
            // control stream.
            ("a first message other than SETUP, §6.4.1", not_setup, 0x200),
            (
                "a token of an unknown Alias Type, §8.9",
                token(&[0x7]),
                0x16,
            ),
            (
                "a token that deletes an alias, §9.1.4",
                token(&[0x0, 1]),
                0x304,
            ),
            (
                "a token that uses an alias, §9.1.4",
                token(&[0x2, 1]),
                0x304,
            ),
        ] {
            // Arrange
            let (client, server) =
                connect_transports_for("draft23-bad-setup", "moqt", Version::Draft23).await;
            let control = StreamSender::new(client.open_uni().await.unwrap());
            control.send(&first_message).await.unwrap();

            // Act
            let accepted = within(accept(Revision::Draft23, &server)).await;
            let closed = within(client.closed()).await.code;

            // Assert
            assert!(accepted.is_err(), "{rule}");
            assert_eq!(closed, Some(code), "{rule}");
        }
    }

    #[tokio::test]
    async fn the_server_closes_a_session_whose_first_control_message_is_no_setup() {
        for (case, first_message, finished) in [
            (
                "REQUEST_OK first",
                encode_empty_request_ok(Revision::Draft18).unwrap(),
                false,
            ),
            // PATH (0x01) without its length
            (
                "a truncated Setup Option",
                frame(Revision::Draft18, SETUP, &[0x01]).unwrap(),
                false,
            ),
            (
                "a control stream finished before SETUP",
                BytesMut::new(),
                true,
            ),
        ] {
            // Arrange
            let (client, server) =
                connect_transports_for("draft18-no-setup", "moqt", Version::Draft18).await;
            let control = StreamSender::new(client.open_uni().await.unwrap());
            control.send(&first_message).await.unwrap();
            if finished {
                control.close().await.unwrap();
            }

            // Act
            let accepted = within(accept(Revision::Draft18, &server)).await;
            let closed = within(client.closed()).await.code;

            // Assert: PROTOCOL_VIOLATION (0x3), draft-18 §3.3
            assert!(accepted.is_err(), "{case}");
            assert_eq!(closed, Some(0x3), "{case}");
        }
    }

    #[tokio::test]
    async fn the_server_closes_a_session_whose_setup_token_it_cannot_accept() {
        for (case, token, code) in [
            ("DELETE", &[0x0, 1][..], 0x3),
            ("USE_ALIAS", &[0x2, 1][..], 0x3),
            ("an unknown Alias Type", &[0x7][..], 0x6),
        ] {
            // Arrange: a SETUP with one AUTHORIZATION TOKEN option (0x03)
            let (client, server) =
                connect_transports_for("draft18-setup-token", "moqt", Version::Draft18).await;
            let control = StreamSender::new(client.open_uni().await.unwrap());
            let option = [&[0x03, token.len() as u8][..], token].concat();
            control
                .send(&frame(Revision::Draft18, SETUP, &option).unwrap())
                .await
                .unwrap();

            // Act
            let accepted = within(accept(Revision::Draft18, &server)).await;
            let closed = within(client.closed()).await.code;

            // Assert: draft-18 §10.2.2, PROTOCOL_VIOLATION (0x3) for an alias
            // and KEY_VALUE_FORMATTING_ERROR (0x6) for a broken Token
            assert!(accepted.is_err(), "{case}");
            assert_eq!(closed, Some(code), "{case}");
        }
    }

    #[tokio::test]
    async fn the_client_closes_a_session_whose_first_server_message_is_no_setup() {
        // Arrange
        let (client, server) =
            connect_transports_for("draft18-no-server-setup", "moqt", Version::Draft18).await;
        let target = ConnectTarget::parse("moqt://localhost").unwrap();
        let server_task = async {
            let control = StreamSender::new(server.open_uni().await.unwrap());
            control
                .send(&encode_empty_request_ok(Revision::Draft18).unwrap())
                .await
                .unwrap();
            server.closed().await.code
        };

        // Act
        let (connected, code) = within(async {
            tokio::join!(
                connect(Revision::Draft18, &client, None, &target, 0),
                server_task
            )
        })
        .await;

        // Assert: PROTOCOL_VIOLATION (0x3), draft-18 §3.3
        assert!(connected.is_err());
        assert_eq!(code, Some(0x3));
    }

    #[tokio::test]
    async fn the_server_closes_a_native_quic_session_whose_path_is_malformed() {
        // Act
        let (error, code) = accept_client_setup_with("moqt", Some("localhost"), Some("moq")).await;

        // Assert: MALFORMED_PATH (0x9)
        assert_eq!(code, Some(0x9), "{error:#}");
    }

    #[tokio::test]
    async fn the_server_closes_a_web_transport_session_with_an_authority_or_path() {
        // Act
        let (authority_error, authority_code) =
            accept_client_setup_with("https", Some("localhost"), None).await;
        let (path_error, path_code) = accept_client_setup_with("https", None, Some("/moq")).await;

        // Assert: INVALID_AUTHORITY (0x19) and INVALID_PATH (0x8)
        assert_eq!(authority_code, Some(0x19), "{authority_error:#}");
        assert_eq!(path_code, Some(0x8), "{path_error:#}");
    }

    #[tokio::test]
    async fn the_client_closes_a_session_whose_server_setup_has_an_authority() {
        // Arrange
        let (client, server) =
            connect_transports_for("draft18-server-setup-authority", "moqt", Version::Draft18)
                .await;
        let target = ConnectTarget::parse("moqt://localhost").unwrap();
        let server_task = async {
            let mut peer = MessageReceiver::new(
                server.accept_uni().await.unwrap(),
                MessageDecoder(Revision::Draft18),
            );
            receive_setup(Revision::Draft18, &server, &mut peer)
                .await
                .unwrap();
            let control = StreamSender::new(server.open_uni().await.unwrap());
            let setup = SetupMessage {
                authority: Some("localhost".to_string()),
                ..SetupMessage::default()
            };
            control
                .send(&encode_setup(Revision::Draft18, &setup).unwrap())
                .await
                .unwrap();
            server.closed().await.code
        };

        // Act
        let (connected, code) = within(async {
            tokio::join!(
                connect(Revision::Draft18, &client, None, &target, 0),
                server_task
            )
        })
        .await;

        // Assert: INVALID_AUTHORITY (0x19)
        assert!(connected.is_err());
        assert_eq!(code, Some(0x19));
    }

    /// A SUBGROUP_HEADER of Group 0 under `track_alias`, then one Object.
    fn subgroup_stream(track_alias: u64) -> BytesMut {
        let mut bytes = BytesMut::from(&[0x10][..]);
        codec::put_vi64(&mut bytes, track_alias);
        // Group 0, Priority 0, then ID Delta 0 and a 2-byte Payload
        bytes.extend_from_slice(&[0, 0, 0, 2, b'h', b'i']);
        bytes
    }

    async fn send_uni(transport_connection: &BoxedConnection, bytes: &BytesMut) -> StreamSender {
        let sender = StreamSender::new(transport_connection.open_uni().await.unwrap());
        sender.send(bytes).await.unwrap();
        sender
    }

    #[tokio::test]
    async fn an_object_stream_ahead_of_the_control_stream_is_read_once_set_up() {
        // Arrange: §3.3, a client that publishes without waiting for the
        // server's SETUP, its Object stream reaching the server first
        let (client, server) =
            connect_transports_for("draft18-early-data", "moqt", Version::Draft18).await;
        let _data = send_uni(&client, &subgroup_stream(1)).await;
        let target = ConnectTarget::parse("moqt://localhost").unwrap();
        let setup = encode_setup(Revision::Draft18, &client_setup(&target, None, 0)).unwrap();
        let _control = send_uni(&client, &setup).await;

        // Act
        let setup = within(version::accept(&server, &[Version::Draft18]))
            .await
            .unwrap();
        let server = Handshake {
            transport_connection: server,
            setup,
            max_filter_ranges: 0,
        };
        let server = server.accept(&Span::current()).await.unwrap();
        let mut payload = BytesMut::new();
        codec::put_vi64(&mut payload, 0);
        codec::put_full_track_name(
            &mut payload,
            &TrackNamespace::from(["ns"]),
            &TrackName::from("track"),
        )
        .unwrap();
        codec::put_vi64(&mut payload, 1);
        parameters::put_parameters(Revision::Draft18, &mut payload, &[]).unwrap();
        codec::put_key_value_pairs(&mut payload, &[]).unwrap();
        let (publish_sender, _publish_receiver) = client.open_bi().await.unwrap();
        let publish_sender = StreamSender::new(publish_sender);
        publish_sender
            .send(&messages::frame(Revision::Draft18, messages::PUBLISH, &payload).unwrap())
            .await
            .unwrap();
        let subscription = within(accept_publish(&server)).await;
        let mut receiver = within(data_receiver(&server, &subscription)).await;
        let mut subgroup = within(next_subgroup(&mut receiver)).await;
        let Some(Subgroup::Header(_)) = within(subgroup.receive()).await.unwrap() else {
            panic!("expected the subgroup header");
        };
        let object = within(subgroup.receive()).await.unwrap();

        // Assert
        let Some(Subgroup::Object(object)) = object else {
            panic!("expected the Object, got {object:?}");
        };
        assert_eq!(object.payload, Bytes::from_static(b"hi"));
    }

    #[tokio::test]
    async fn an_object_stream_ahead_of_the_server_setup_leaves_the_client_connected() {
        // Arrange
        let (client, server) =
            connect_transports_for("draft18-early-server-data", "moqt", Version::Draft18).await;
        let target = ConnectTarget::parse("moqt://localhost").unwrap();
        let server_task = async {
            let data = send_uni(&server, &subgroup_stream(1)).await;
            let setup = encode_setup(Revision::Draft18, &SetupMessage::default()).unwrap();
            (data, send_uni(&server, &setup).await)
        };

        // Act
        let (connected, _streams) = within(async {
            tokio::join!(
                connect(Revision::Draft18, &client, None, &target, 0),
                server_task
            )
        })
        .await;

        // Assert
        assert!(connected.is_ok(), "{:?}", connected.err());
    }

    #[tokio::test]
    async fn object_streams_over_the_limit_ahead_of_the_control_stream_are_stopped() {
        // Arrange
        let (client, server) =
            connect_transports_for("draft18-early-limit", "moqt", Version::Draft18).await;
        let mut streams = Vec::new();
        for _ in 0..=MAX_EARLY_STREAMS {
            streams.push(send_uni(&client, &subgroup_stream(1)).await);
        }
        let setup = encode_setup(Revision::Draft18, &SetupMessage::default()).unwrap();
        let _control = send_uni(&client, &setup).await;

        // Act
        let (mut control, early_streams) =
            within(accept_control_stream(Revision::Draft18, &server))
                .await
                .unwrap();
        let first_message = within(control.receive()).await.unwrap();
        let stopped = within(streams.last().unwrap().stopped()).await;

        // Assert
        assert_eq!(early_streams.len(), MAX_EARLY_STREAMS);
        assert!(matches!(first_message, Some(Message::Setup(_))));
        assert_eq!(
            stopped,
            Some(error_codes::stream_reset_code_to_wire(
                Revision::Draft18,
                DataStreamResetCode::ExcessiveLoad
            ))
        );
    }

    #[tokio::test]
    async fn an_object_stream_reset_ahead_of_the_control_stream_is_skipped() {
        // Arrange
        let (client, server) =
            connect_transports_for("draft18-early-reset", "moqt", Version::Draft18).await;
        let data = StreamSender::new(client.open_uni().await.unwrap());
        data.reset(0).await.unwrap();
        let setup = encode_setup(Revision::Draft18, &SetupMessage::default()).unwrap();
        let _control = send_uni(&client, &setup).await;

        // Act
        let (mut control, early_streams) =
            within(accept_control_stream(Revision::Draft18, &server))
                .await
                .unwrap();
        let first_message = within(control.receive()).await.unwrap();

        // Assert
        assert!(early_streams.is_empty());
        assert!(matches!(first_message, Some(Message::Setup(_))));
    }

    proptest! {
        #[test]
        fn a_stream_read_for_its_type_replays_every_byte(
            stream_type in prop_oneof![0u64..=0x80, Just(0x2F00), any::<u64>()],
            rest in proptest::collection::vec(any::<u8>(), 0..24),
            chunk in 1usize..12,
        ) {
            // Arrange: the stream in chunks of `chunk` bytes, then its end
            let mut bytes = BytesMut::new();
            codec::put_vi64(&mut bytes, stream_type);
            bytes.extend_from_slice(&rest);
            let (peer, from_peer) = tokio::sync::mpsc::unbounded_channel();
            for part in bytes.chunks(chunk) {
                peer.send(Bytes::copy_from_slice(part)).unwrap();
            }
            drop(peer);
            let stream = Box::new(ScriptedReceiveStream::new(from_peer));

            // Act
            let (read_type, replayed) = futures::executor::block_on(async {
                let (read_type, mut stream) = read_stream_type(stream).await.unwrap();
                let mut replayed = Vec::new();
                loop {
                    let mut part = [0; 7];
                    let mut buf = ReadBuf::new(&mut part);
                    poll_fn(|cx| stream.poll_read(cx, &mut buf)).await.unwrap();
                    if buf.filled().is_empty() {
                        break (read_type, replayed);
                    }
                    replayed.extend_from_slice(buf.filled());
                }
            });

            // Assert
            prop_assert_eq!(read_type, Some(stream_type));
            prop_assert_eq!(&replayed[..], &bytes[..]);
        }
    }
}
