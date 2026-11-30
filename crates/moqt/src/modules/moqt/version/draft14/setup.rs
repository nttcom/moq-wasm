use crate::modules::moqt::{
    control_plane::{
        constants::{self, MOQ_TRANSPORT_VERSION},
        control_messages::{
            control_message_type::ControlMessageType,
            messages::{
                client_setup::ClientSetup,
                parameters::{
                    authorization_token::AuthorizationToken, setup_parameters::SetupParameter,
                },
                server_setup::ServerSetup,
            },
        },
    },
    data_plane::stream::{
        bi_stream_sender::BiStreamSender, received_message::ReceivedMessage,
        stream_receiver::BiStreamReceiver,
    },
};
use crate::modules::{
    moqt::{
        data_plane::codec::control_message_decoder::ControlMessageDecoder,
        version::{
            IMPLEMENTATION, Version,
            draft14::{ControlChannel, REQUEST_ID_WINDOW},
            setup_uri::{check_client_setup, check_server_setup},
        },
    },
    telemetry::{current_traceparent, server_declares_trace_context},
    transport::{connect_target::ConnectTarget, transport_connection::BoxedConnection},
};

/// §9.3.2.1 / §9.3.2.2: over native QUIC the client states the URI's
/// authority and path; over WebTransport the CONNECT request carries them.
fn client_setup_parameters(
    target: &ConnectTarget,
    authorization_token: Option<&str>,
) -> SetupParameter {
    let (authority, path) = target.quic_uri_parts().unzip();
    SetupParameter {
        path,
        max_request_id: REQUEST_ID_WINDOW,
        authorization_token: authorization_token
            .map(AuthorizationToken::use_value_utf8)
            .into_iter()
            .collect(),
        max_auth_token_cache_size: None,
        authority,
        moq_implementation: Some(IMPLEMENTATION.to_string()),
        trace_context: true,
        traceparent: current_traceparent(),
    }
}

async fn send_client_setup(
    send_stream: &mut BiStreamSender,
    setup_param: SetupParameter,
) -> anyhow::Result<()> {
    let payload = ClientSetup::new(vec![constants::MOQ_TRANSPORT_VERSION], setup_param).encode()?;
    send_stream
        .send(ControlMessageType::ClientSetup, payload)
        .await?;
    tracing::info!(supported_versions = ?[constants::MOQ_TRANSPORT_VERSION], "CLIENT_SETUP sent");
    Ok(())
}

async fn receive_server_setup(
    receive_stream: &mut BiStreamReceiver,
) -> anyhow::Result<ServerSetup> {
    let received_message = match receive_stream.receive().await {
        Ok(Some(b)) => b,
        Ok(None) => {
            anyhow::bail!("Stream ended before receiving server setup.")
        }
        Err(error) => {
            anyhow::bail!("Stream failed before receiving server setup: {error}")
        }
    };
    match received_message {
        ReceivedMessage::ServerSetup(server_setup) => {
            tracing::info!(
                selected_version = server_setup.selected_version,
                "SERVER_SETUP received"
            );
            Ok(server_setup)
        }
        _ => anyhow::bail!("Protocol violation: the first control message is not SERVER_SETUP"),
    }
}

async fn receive_client_setup(
    receive_stream: &mut BiStreamReceiver,
) -> anyhow::Result<ClientSetup> {
    let received_message = match receive_stream.receive().await {
        Ok(Some(b)) => b,
        Ok(None) => {
            anyhow::bail!("Stream ended before receiving client setup.")
        }
        Err(error) => {
            anyhow::bail!("Stream failed before receiving client setup: {error}")
        }
    };
    match received_message {
        ReceivedMessage::ClientSetup(client_setup) => {
            tracing::info!(
                supported_versions = ?client_setup.supported_versions,
                "CLIENT_SETUP received"
            );
            Ok(client_setup)
        }
        _ => anyhow::bail!("Protocol violation: the first control message is not CLIENT_SETUP"),
    }
}

async fn send_server_setup(send_stream: &mut BiStreamSender) -> anyhow::Result<()> {
    let setup_param = SetupParameter {
        path: None,
        max_request_id: REQUEST_ID_WINDOW,
        authorization_token: vec![],
        authority: None,
        max_auth_token_cache_size: None,
        moq_implementation: Some(IMPLEMENTATION.to_string()),
        trace_context: server_declares_trace_context(),
        traceparent: None,
    };
    let payload = ServerSetup::new(MOQ_TRANSPORT_VERSION, setup_param).encode()?;
    Ok(send_stream
        .send(ControlMessageType::ServerSetup, payload)
        .await
        .inspect(|_| {
            tracing::info!(
                selected_version = MOQ_TRANSPORT_VERSION,
                "SERVER_SETUP sent"
            )
        })?)
}

/// Opens the control stream and exchanges CLIENT_SETUP / SERVER_SETUP
/// (§3.3).
pub(crate) async fn connect(
    transport_connection: &BoxedConnection,
    authorization_token: Option<&str>,
    target: &ConnectTarget,
) -> anyhow::Result<(ControlChannel, BiStreamReceiver)> {
    let (send_stream, receive_stream) = transport_connection.open_bi().await?;
    let mut send_stream = BiStreamSender::new(send_stream);
    let mut receive_stream = BiStreamReceiver::new(receive_stream, ControlMessageDecoder);
    send_client_setup(
        &mut send_stream,
        client_setup_parameters(target, authorization_token),
    )
    .await?;
    let server_setup = receive_server_setup(&mut receive_stream).await?;
    let parameters = &server_setup.setup_parameters;
    if let Err(violation) =
        check_server_setup(parameters.authority.as_deref(), parameters.path.as_deref())
    {
        return Err(violation
            .close(transport_connection, Version::Draft14)
            .await);
    }
    Ok((
        ControlChannel::new(
            send_stream,
            0,
            server_setup.setup_parameters.max_request_id,
            server_setup.setup_parameters.trace_context,
        ),
        receive_stream,
    ))
}

/// Accepts the control stream and reads CLIENT_SETUP; SERVER_SETUP waits
/// for `ServerHandshake::accept`.
pub(crate) async fn accept(
    transport_connection: &BoxedConnection,
) -> anyhow::Result<ServerHandshake> {
    let (send_stream, receive_stream) = transport_connection.accept_bi().await?;
    let mut receive_stream = BiStreamReceiver::new(receive_stream, ControlMessageDecoder);
    let client_setup = receive_client_setup(&mut receive_stream).await?;
    let parameters = &client_setup.setup_parameters;
    if let Err(violation) = check_client_setup(
        &transport_connection.negotiated_protocol(),
        parameters.authority.as_deref(),
        parameters.path.as_deref(),
    ) {
        return Err(violation
            .close(transport_connection, Version::Draft14)
            .await);
    }
    Ok(ServerHandshake {
        client_setup,
        send_stream: BiStreamSender::new(send_stream),
        receive_stream,
    })
}

pub(crate) struct ServerHandshake {
    pub(crate) client_setup: ClientSetup,
    send_stream: BiStreamSender,
    receive_stream: BiStreamReceiver,
}

impl ServerHandshake {
    pub(crate) async fn accept(mut self) -> anyhow::Result<(ControlChannel, BiStreamReceiver)> {
        send_server_setup(&mut self.send_stream).await?;
        Ok((
            ControlChannel::new(
                self.send_stream,
                1,
                self.client_setup.setup_parameters.max_request_id,
                self.client_setup.setup_parameters.trace_context,
            ),
            self.receive_stream,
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
        let parameters = client_setup_parameters(&target, Some("jwt"));

        // Assert
        assert_eq!(parameters.authority.as_deref(), Some("relay.example:4443"));
        assert_eq!(parameters.path.as_deref(), Some("/moq?room=1"));
        assert_eq!(parameters.authorization_token.len(), 1);
    }

    #[test]
    fn a_web_transport_client_leaves_authority_and_path_to_connect() {
        // Arrange
        let target = ConnectTarget::parse("https://relay.example/moq").unwrap();

        // Act
        let parameters = client_setup_parameters(&target, None);

        // Assert
        assert_eq!(parameters.authority, None);
        assert_eq!(parameters.path, None);
    }

    /// Sends a CLIENT_SETUP with `authority` and `path` on `scheme` and
    /// returns the server's setup error and the code the client saw.
    async fn accept_client_setup_with(
        scheme: &str,
        authority: Option<&str>,
        path: Option<&str>,
    ) -> (anyhow::Error, Option<u32>) {
        let (client, server) =
            connect_transports_for("draft14-client-setup-uri", scheme, Version::Draft14).await;
        let (send_stream, _receive_stream) = client.open_bi().await.unwrap();
        let mut parameters =
            client_setup_parameters(&ConnectTarget::parse("https://localhost").unwrap(), None);
        parameters.authority = authority.map(str::to_string);
        parameters.path = path.map(str::to_string);
        let mut send_stream = BiStreamSender::new(send_stream);
        send_client_setup(&mut send_stream, parameters)
            .await
            .unwrap();
        let error = within(accept(&server))
            .await
            .err()
            .expect("the server accepted the CLIENT_SETUP");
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
    async fn the_client_closes_a_session_whose_server_setup_has_a_path() {
        // Arrange: the server answers CLIENT_SETUP with a PATH
        let (client, server) =
            connect_transports_for("draft14-server-setup-path", "moqt", Version::Draft14).await;
        let target = ConnectTarget::parse("moqt://localhost").unwrap();
        let server_task = async {
            let (send_stream, receive_stream) = server.accept_bi().await.unwrap();
            let mut receive_stream = BiStreamReceiver::new(receive_stream, ControlMessageDecoder);
            receive_client_setup(&mut receive_stream).await.unwrap();
            let mut parameters = client_setup_parameters(&target, None);
            parameters.authority = None;
            let payload = ServerSetup::new(MOQ_TRANSPORT_VERSION, parameters)
                .encode()
                .unwrap();
            let send_stream = BiStreamSender::new(send_stream);
            send_stream
                .send(ControlMessageType::ServerSetup, payload)
                .await
                .unwrap();
            server.closed().await.code
        };

        // Act
        let (connected, code) =
            within(async { tokio::join!(connect(&client, None, &target), server_task) }).await;

        // Assert: INVALID_PATH (0x8)
        assert!(connected.is_err());
        assert_eq!(code, Some(0x8));
    }
}
