use super::{
    ControlChannel,
    message_stream::{MessageDecoder, MessageReceiver},
    messages::{Message, SetupMessage, encode_setup},
};
use crate::modules::moqt::version::{
    IMPLEMENTATION, Version,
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
    transport_connection: &BoxedConnection,
    peer: &mut MessageReceiver,
) -> anyhow::Result<SetupMessage> {
    let (code, error) = match peer.receive().await {
        Ok(Some(Message::Setup(setup))) => return Ok(setup),
        Ok(Some(_)) => (
            TerminationErrorCode::ProtocolViolation,
            anyhow::anyhow!("Protocol violation: the control stream does not begin with SETUP"),
        ),
        Err(StreamReceiveError::Closed(ReadError::ConnectionLost)) => {
            anyhow::bail!("Connection lost before receiving SETUP.")
        }
        // §3.3: closing a control stream is a PROTOCOL_VIOLATION.
        Ok(None) | Err(StreamReceiveError::Closed(_)) => (
            TerminationErrorCode::ProtocolViolation,
            anyhow::anyhow!("Stream ended before receiving SETUP."),
        ),
        Err(error) => (
            peer.violation_code()
                .unwrap_or(TerminationErrorCode::ProtocolViolation),
            anyhow::anyhow!("Stream failed before receiving SETUP: {error}"),
        ),
    };
    close_setup(
        transport_connection,
        Version::Draft18,
        code,
        "invalid SETUP",
    )
    .await;
    Err(error)
}

fn client_setup(target: &ConnectTarget, authorization_token: Option<&str>) -> SetupMessage {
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
    }
}

pub(crate) async fn connect(
    transport_connection: &BoxedConnection,
    authorization_token: Option<&str>,
    target: &ConnectTarget,
) -> anyhow::Result<(ControlChannel, MessageReceiver)> {
    let control = StreamSender::new(transport_connection.open_uni().await?);
    control
        .send(&encode_setup(&client_setup(target, authorization_token))?)
        .await?;
    let mut peer = MessageReceiver::new(transport_connection.accept_uni().await?, MessageDecoder);
    let setup = receive_setup(transport_connection, &mut peer).await?;
    tracing::debug!(?setup.implementation, "Received SETUP");
    if let Err(violation) = check_server_setup(setup.authority.as_deref(), setup.path.as_deref()) {
        return Err(violation
            .close(transport_connection, Version::Draft18)
            .await);
    }
    Ok((
        ControlChannel::new(control, 0, setup.declares_trace_context),
        peer,
    ))
}

pub(crate) async fn accept(
    transport_connection: &BoxedConnection,
) -> anyhow::Result<ServerHandshake> {
    let mut peer = MessageReceiver::new(transport_connection.accept_uni().await?, MessageDecoder);
    let client_setup = receive_setup(transport_connection, &mut peer).await?;
    tracing::debug!(?client_setup.implementation, "Received SETUP");
    if let Err(violation) = check_client_setup(
        &transport_connection.negotiated_protocol(),
        client_setup.authority.as_deref(),
        client_setup.path.as_deref(),
    ) {
        return Err(violation
            .close(transport_connection, Version::Draft18)
            .await);
    }
    // §10.2.2
    if client_setup.authorization_tokens.iter().any(|token| {
        matches!(
            token,
            AuthorizationToken::Delete { .. } | AuthorizationToken::UseAlias { .. }
        )
    }) {
        const REASON: &str = "SETUP token refers to an alias";
        close_setup(
            transport_connection,
            Version::Draft18,
            TerminationErrorCode::ProtocolViolation,
            REASON,
        )
        .await;
        anyhow::bail!(REASON);
    }
    Ok(ServerHandshake { client_setup, peer })
}

pub(crate) struct ServerHandshake {
    pub(crate) client_setup: SetupMessage,
    peer: MessageReceiver,
}

impl ServerHandshake {
    pub(crate) async fn accept(
        self,
        transport_connection: &BoxedConnection,
    ) -> anyhow::Result<(ControlChannel, MessageReceiver)> {
        let control = StreamSender::new(transport_connection.open_uni().await?);
        let setup = SetupMessage {
            implementation: Some(IMPLEMENTATION.to_string()),
            declares_trace_context: server_declares_trace_context(),
            ..SetupMessage::default()
        };
        control.send(&encode_setup(&setup)?).await?;
        Ok((
            ControlChannel::new(control, 1, self.client_setup.declares_trace_context),
            self.peer,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;

    use crate::modules::moqt::version::draft18::messages::{SETUP, encode_empty_request_ok, frame};
    use crate::modules::test_support::{connect_transports_for, within};

    #[test]
    fn a_native_quic_client_states_the_authority_and_path() {
        // Arrange
        let target = ConnectTarget::parse("moqt://relay.example:4443/moq?room=1").unwrap();

        // Act
        let setup = client_setup(&target, Some("jwt"));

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
        let setup = client_setup(&target, None);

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
        control.send(&encode_setup(&setup).unwrap()).await.unwrap();
        let error = within(accept(&server))
            .await
            .err()
            .expect("the server accepted the SETUP");
        (error, within(client.closed()).await.code)
    }

    #[tokio::test]
    async fn the_server_closes_a_session_whose_first_control_message_is_no_setup() {
        for (case, first_message, finished) in [
            (
                "REQUEST_OK first",
                encode_empty_request_ok().unwrap(),
                false,
            ),
            // PATH (0x01) without its length
            (
                "a truncated Setup Option",
                frame(SETUP, &[0x01]).unwrap(),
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
            let accepted = within(accept(&server)).await;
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
            control.send(&frame(SETUP, &option).unwrap()).await.unwrap();

            // Act
            let accepted = within(accept(&server)).await;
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
                .send(&encode_empty_request_ok().unwrap())
                .await
                .unwrap();
            server.closed().await.code
        };

        // Act
        let (connected, code) =
            within(async { tokio::join!(connect(&client, None, &target), server_task) }).await;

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
            let mut peer = MessageReceiver::new(server.accept_uni().await.unwrap(), MessageDecoder);
            receive_setup(&server, &mut peer).await.unwrap();
            let control = StreamSender::new(server.open_uni().await.unwrap());
            let setup = SetupMessage {
                authority: Some("localhost".to_string()),
                ..SetupMessage::default()
            };
            control.send(&encode_setup(&setup).unwrap()).await.unwrap();
            server.closed().await.code
        };

        // Act
        let (connected, code) =
            within(async { tokio::join!(connect(&client, None, &target), server_task) }).await;

        // Assert: INVALID_AUTHORITY (0x19)
        assert!(connected.is_err());
        assert_eq!(code, Some(0x19));
    }
}
