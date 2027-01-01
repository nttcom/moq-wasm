//! quinn allocates state for every stream a peer may open, on each connection.
//! A server therefore announces few at the handshake, and the configured limit
//! once the peer has used half of them.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::modules::transport::MAX_CONCURRENT_UNI_STREAMS;

const MAX_HANDSHAKE_STREAMS: u32 = 128;

const RAISE_AFTER_ACCEPTED: u64 = MAX_HANDSHAKE_STREAMS as u64 / 2;

/// The remote streams of one direction a server announces at the handshake,
/// when `limit` is the configured one.
pub(crate) fn handshake_streams(limit: u32) -> u32 {
    if limit <= MAX_HANDSHAKE_STREAMS {
        return limit;
    }
    // quinn sends MAX_STREAMS only for a raise of more than an eighth of the
    // new limit, so the peer would not hear of a smaller one.
    MAX_HANDSHAKE_STREAMS.min(limit - limit / 8 - 1)
}

/// Raises the stream limits of one server connection as its peer uses them.
#[derive(Debug)]
pub(crate) struct StreamAllowance {
    max_concurrent_bidi_streams: u32,
    accepted_uni: AtomicU64,
    accepted_bi: AtomicU64,
}

impl StreamAllowance {
    pub(crate) fn new(max_concurrent_bidi_streams: u32) -> Self {
        Self {
            max_concurrent_bidi_streams,
            accepted_uni: AtomicU64::new(0),
            accepted_bi: AtomicU64::new(0),
        }
    }

    pub(crate) fn accepted_uni(&self, connection: &quinn::Connection) {
        if self.accepted_uni.fetch_add(1, Ordering::Relaxed) + 1 == RAISE_AFTER_ACCEPTED {
            connection.set_max_concurrent_uni_streams(MAX_CONCURRENT_UNI_STREAMS.into());
        }
    }

    pub(crate) fn accepted_bi(&self, connection: &quinn::Connection) {
        if self.accepted_bi.fetch_add(1, Ordering::Relaxed) + 1 == RAISE_AFTER_ACCEPTED {
            connection.set_max_concurrent_bi_streams(self.max_concurrent_bidi_streams.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;
    use futures::FutureExt;

    use crate::modules::{
        moqt::{
            domains::endpoint::ServerConfig,
            version::{DEFAULT_VERSIONS, application_protocols},
        },
        test_support::{connect_transports_to, self_signed_server_config, within},
        transport::{
            DEFAULT_MAX_CONCURRENT_BIDI_STREAMS, MAX_CONCURRENT_UNI_STREAMS,
            native::native_connection_creator::NativeConnectionCreator,
            qmux::in_memory::read_to_end,
            quic::quic_connection_creator::QUICConnectionCreator,
            transport_connection::{BoxedConnection, BoxedReceiveStream, BoxedSendStream},
        },
    };

    #[derive(Clone, Copy, Debug)]
    enum Server {
        Quic,
        NativeQuic,
        WebTransport,
    }

    const SERVERS: [Server; 3] = [Server::Quic, Server::NativeQuic, Server::WebTransport];

    impl Server {
        async fn connect(self, config: &ServerConfig) -> (BoxedConnection, BoxedConnection) {
            let protocols = application_protocols(DEFAULT_VERSIONS).unwrap();
            let server = protocols.clone();
            match self {
                Self::Quic => {
                    connect_transports_to::<QUICConnectionCreator>(
                        config, "moqt", "", server, protocols,
                    )
                    .await
                }
                Self::NativeQuic => {
                    connect_transports_to::<NativeConnectionCreator>(
                        config, "moqt", "", server, protocols,
                    )
                    .await
                }
                Self::WebTransport => {
                    connect_transports_to::<NativeConnectionCreator>(
                        config, "https", "/moq", server, protocols,
                    )
                    .await
                }
            }
        }

        /// The streams of each direction HTTP/3 keeps open for itself.
        fn http3_streams(self) -> u32 {
            match self {
                Self::WebTransport => 1,
                Self::Quic | Self::NativeQuic => 0,
            }
        }
    }

    /// The client opens and writes on `count` streams, which the server
    /// accepts; returns both halves, still open.
    async fn hold_uni(
        client: &BoxedConnection,
        server: &BoxedConnection,
        count: u32,
    ) -> (Vec<BoxedSendStream>, Vec<BoxedReceiveStream>) {
        let byte = BytesMut::zeroed(1);
        within(async {
            tokio::join!(
                async {
                    let mut sent = Vec::new();
                    for _ in 0..count {
                        let mut stream = client.open_uni().await.unwrap();
                        stream.send(&byte).await.unwrap();
                        sent.push(stream);
                    }
                    sent
                },
                async {
                    let mut accepted = Vec::new();
                    for _ in 0..count {
                        accepted.push(server.accept_uni().await.unwrap());
                    }
                    accepted
                },
            )
        })
        .await
    }

    async fn hold_bi(client: &BoxedConnection, server: &BoxedConnection, count: u32) -> impl Sized {
        let byte = BytesMut::zeroed(1);
        within(async {
            tokio::join!(
                async {
                    let mut sent = Vec::new();
                    for _ in 0..count {
                        let (mut send, receive) = client.open_bi().await.unwrap();
                        send.send(&byte).await.unwrap();
                        sent.push((send, receive));
                    }
                    sent
                },
                async {
                    let mut accepted = Vec::new();
                    for _ in 0..count {
                        accepted.push(server.accept_bi().await.unwrap());
                    }
                    accepted
                },
            )
        })
        .await
    }

    #[tokio::test]
    async fn a_client_holds_as_many_streams_open_as_the_server_is_configured_for() {
        for server_kind in SERVERS {
            // Arrange: 129 is a limit barely above the handshake's
            for bidi in [DEFAULT_MAX_CONCURRENT_BIDI_STREAMS, 129] {
                let config = ServerConfig {
                    max_concurrent_bidi_streams: bidi,
                    ..self_signed_server_config("allowance-raised")
                };
                let (client, server) = server_kind.connect(&config).await;
                let taken = server_kind.http3_streams();

                // Act / Assert: `hold_*` ends only once every stream is open
                let _uni = hold_uni(&client, &server, MAX_CONCURRENT_UNI_STREAMS - taken).await;
                let _bi = hold_bi(&client, &server, bidi - taken).await;
            }
        }
    }

    #[tokio::test]
    async fn a_client_whose_streams_are_not_accepted_gets_only_the_handshake_allowance() {
        for server_kind in SERVERS {
            // Arrange
            let config = self_signed_server_config("allowance-handshake");
            let (client, _server) = server_kind.connect(&config).await;

            // Act: without credit an open stays pending
            let mut uni = Vec::new();
            while let Some(stream) = client.open_uni().now_or_never() {
                uni.push(stream.unwrap());
            }
            let mut bi = Vec::new();
            while let Some(stream) = client.try_open_bi().await.unwrap() {
                bi.push(stream);
            }

            // Assert
            let expected = (128 - server_kind.http3_streams()) as usize;
            assert_eq!(
                (uni.len(), bi.len()),
                (expected, expected),
                "{server_kind:?}"
            );
        }
    }

    /// Returns once the client has read what the server wrote now, and with it
    /// any MAX_STREAMS frame the server queued before.
    async fn hear_from(server: &BoxedConnection, client: &BoxedConnection) {
        within(async {
            let mut sent = server.open_uni().await.unwrap();
            sent.send(&BytesMut::zeroed(1)).await.unwrap();
            sent.close().unwrap();
            let mut received = client.accept_uni().await.unwrap();
            read_to_end(&mut received).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn the_limit_is_raised_when_half_of_the_handshake_allowance_is_accepted_and_not_before() {
        for server_kind in SERVERS {
            // Arrange: one stream of each direction short of 64
            let config = self_signed_server_config("allowance-threshold");
            let (client, server) = server_kind.connect(&config).await;
            let taken = server_kind.http3_streams();
            let _held_uni = hold_uni(&client, &server, 63).await;
            let _held_bi = hold_bi(&client, &server, 63).await;
            hear_from(&server, &client).await;

            // Act: open every stream the client has credit for
            let mut uni = Vec::new();
            while let Some(stream) = client.open_uni().now_or_never() {
                uni.push(stream.unwrap());
            }
            let mut bi = Vec::new();
            while let Some(stream) = client.try_open_bi().await.unwrap() {
                bi.push(stream);
            }

            // Assert
            let left = (128 - taken - 63) as usize;
            assert_eq!((uni.len(), bi.len()), (left, left), "{server_kind:?}");

            // Act: the server accepts the 64th of each
            uni[0].send(&BytesMut::zeroed(1)).await.unwrap();
            bi[0].0.send(&BytesMut::zeroed(1)).await.unwrap();
            let _accepted = within(async {
                (
                    server.accept_uni().await.unwrap(),
                    server.accept_bi().await.unwrap(),
                )
            })
            .await;

            // Assert: both limits are now the configured ones
            within(async {
                uni.push(client.open_uni().await.unwrap());
                bi.push(client.open_bi().await.unwrap());
            })
            .await;
            while let Some(stream) = client.open_uni().now_or_never() {
                uni.push(stream.unwrap());
            }
            while let Some(stream) = client.try_open_bi().await.unwrap() {
                bi.push(stream);
            }
            assert_eq!(
                (uni.len() + 63, bi.len() + 63),
                (
                    (MAX_CONCURRENT_UNI_STREAMS - taken) as usize,
                    (DEFAULT_MAX_CONCURRENT_BIDI_STREAMS - taken) as usize
                ),
                "{server_kind:?}"
            );
        }
    }

    #[tokio::test]
    async fn using_one_direction_leaves_the_other_at_the_handshake_allowance() {
        for server_kind in SERVERS {
            // Arrange
            let config = self_signed_server_config("allowance-per-direction");
            let (client, server) = server_kind.connect(&config).await;
            let _uni = hold_uni(&client, &server, 200).await;

            // Act
            let mut bi = Vec::new();
            while let Some(stream) = client.try_open_bi().await.unwrap() {
                bi.push(stream);
            }

            // Assert
            let expected = (128 - server_kind.http3_streams()) as usize;
            assert_eq!(bi.len(), expected, "{server_kind:?}");
        }
    }
}
