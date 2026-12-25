use super::{
    ControlChannel, Revision,
    codec::CloseCode,
    message_stream::{MessageDecoder, MessageReceiver},
    messages::{Message, SetupMessage, encode_setup},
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
        },
        data_plane::stream::{stream_receiver::StreamReceiveError, stream_sender::StreamSender},
        domains::session_creator::close_setup,
    },
    telemetry::{current_traceparent, server_declares_trace_context},
    transport::{
        connect_target::ConnectTarget, read_error::ReadError, transport_connection::BoxedConnection,
    },
};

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
) -> anyhow::Result<(ControlChannel, MessageReceiver)> {
    let control = StreamSender::new(transport_connection.open_uni().await?);
    control
        .send(&encode_setup(
            revision,
            &client_setup(target, authorization_token, max_filter_ranges),
        )?)
        .await?;
    let mut peer = MessageReceiver::new(
        transport_connection.accept_uni().await?,
        MessageDecoder(revision),
    );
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
    Ok((channel, peer))
}

pub(crate) async fn accept(
    revision: Revision,
    transport_connection: &BoxedConnection,
) -> anyhow::Result<ServerHandshake> {
    let mut peer = MessageReceiver::new(
        transport_connection.accept_uni().await?,
        MessageDecoder(revision),
    );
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
        peer,
    })
}

pub(crate) struct ServerHandshake {
    revision: Revision,
    pub(crate) client_setup: SetupMessage,
    peer: MessageReceiver,
}

impl ServerHandshake {
    pub(crate) fn revision(&self) -> Revision {
        self.revision
    }

    pub(crate) async fn accept(
        self,
        transport_connection: &BoxedConnection,
        max_filter_ranges: u64,
    ) -> anyhow::Result<(ControlChannel, MessageReceiver)> {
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
    use crate::modules::moqt::version::{
        Version,
        draft18::messages::{SETUP, SUBSCRIBE_NAMESPACE, encode_empty_request_ok, frame},
    };
    use crate::modules::test_support::{connect_transports_for, within};
    use bytes::BytesMut;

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
        // SUBSCRIBE_NAMESPACE before any SETUP
        let not_setup = frame(Revision::Draft23, SUBSCRIBE_NAMESPACE, &[0, 1, 1, b'n', 0]).unwrap();
        // AUTHORIZATION TOKEN (0x03)
        let token = |token: &[u8]| {
            let option = [&[0x03, token.len() as u8][..], token].concat();
            frame(Revision::Draft23, SETUP, &option).unwrap()
        };
        for (rule, first_message, code) in [
            (
                "MAX_CONTROL_MESSAGE_SIZE below 65535, §9.1.8",
                small_size,
                0x301,
            ),
            ("a first message other than SETUP, §9.1", not_setup, 0x303),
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
}
