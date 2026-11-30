//! The draft-18 SETUP exchange: each endpoint opens a unidirectional
//! control stream that begins with SETUP (§3.3, §10.3).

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
        control_plane::control_messages::messages::parameters::authorization_token::AuthorizationToken,
        data_plane::stream::stream_sender::StreamSender,
    },
    telemetry::{current_traceparent, server_declares_trace_context},
    transport::{connect_target::ConnectTarget, transport_connection::BoxedConnection},
};

async fn receive_setup(peer: &mut MessageReceiver) -> anyhow::Result<SetupMessage> {
    match peer.receive().await {
        Ok(Some(Message::Setup(setup))) => Ok(setup),
        Ok(Some(_)) => {
            anyhow::bail!("Protocol violation: the control stream does not begin with SETUP")
        }
        Ok(None) => anyhow::bail!("Stream ended before receiving SETUP."),
        Err(error) => anyhow::bail!("Stream failed before receiving SETUP: {error}"),
    }
}

/// §10.3.1.1 / §10.3.1.2: over native QUIC the client states the URI's
/// authority and path; over WebTransport the CONNECT request carries them.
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

/// Sends the client's SETUP and reads the server's.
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
    let setup = receive_setup(&mut peer).await?;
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

/// Reads the client's SETUP; the server's waits for `ServerHandshake::accept`.
pub(crate) async fn accept(
    transport_connection: &BoxedConnection,
) -> anyhow::Result<ServerHandshake> {
    let mut peer = MessageReceiver::new(transport_connection.accept_uni().await?, MessageDecoder);
    let client_setup = receive_setup(&mut peer).await?;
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

    /// Sends a SETUP with `authority` and `path` on `scheme` and returns the
    /// server's setup error and the code the client saw.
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
    async fn the_server_closes_a_native_quic_session_whose_path_is_malformed() {
        // Act
        let (error, code) = accept_client_setup_with("moqt", Some("localhost"), Some("moq")).await;

        // Assert: MALFORMED_PATH (0x9)
        assert_eq!(code, Some(0x9), "{error:#}");
    }

    #[tokio::test]
    async fn the_server_closes_a_native_quic_session_whose_authority_is_malformed() {
        // Act
        let (error, code) = accept_client_setup_with("moqt", Some("a b"), Some("/")).await;

        // Assert: MALFORMED_AUTHORITY (0x1A)
        assert_eq!(code, Some(0x1A), "{error:#}");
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
        // Arrange: the server answers SETUP with an AUTHORITY
        let (client, server) =
            connect_transports_for("draft18-server-setup-authority", "moqt", Version::Draft18)
                .await;
        let target = ConnectTarget::parse("moqt://localhost").unwrap();
        let server_task = async {
            let mut peer = MessageReceiver::new(server.accept_uni().await.unwrap(), MessageDecoder);
            receive_setup(&mut peer).await.unwrap();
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
