mod address_range;
mod session_timer;

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use anyhow::{Context, Result, anyhow};
use rsipstack::{
    EndpointBuilder,
    dialog::{
        DialogId,
        authenticate::Credential,
        dialog::{DialogState, DialogStateReceiver},
        dialog_layer::DialogLayer,
        invitation::{InviteAsyncResult, InviteOption},
        invite_dialog::InviteDialog,
    },
    sip::{Header, Method, StatusCode, Uri, prelude::HeadersExt},
    transaction::transaction::Transaction,
    transport::{
        TransportLayer,
        tls::{TlsConfig, TlsListenerConnection},
    },
};
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;

pub(crate) use address_range::{AddressRange, parse_ranges};
use session_timer::{InviteTimer, invite_headers, min_se};
pub(crate) use session_timer::{Refresher, SessionTimer};

const USER_AGENT: &str = "moq-wasm sip-gateway";

pub(crate) struct TrunkSettings {
    pub(crate) host: String,
    pub(crate) ca_certificates: Vec<u8>,
    pub(crate) credential: Option<(String, String)>,
    pub(crate) signalling_addresses: Vec<AddressRange>,
}

pub(crate) struct ListenSettings {
    pub(crate) address: SocketAddr,
    pub(crate) public_address: Option<SocketAddr>,
    pub(crate) certificate: Vec<u8>,
    pub(crate) private_key: Vec<u8>,
}

pub(crate) struct SipTrunk {
    dialog_layer: Arc<DialogLayer>,
    host: String,
    credential: Option<Credential>,
    cancel: CancellationToken,
    _endpoint_task: JoinHandle<()>,
    _request_task: JoinHandle<()>,
}

pub(crate) struct InboundInvite {
    pub(crate) dialog: InviteDialog,
    pub(crate) states: DialogStateReceiver,
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) offer: String,
    pub(crate) timer: Option<SessionTimer>,
}

pub(crate) struct OutboundInvite {
    pub(crate) dialog: InviteDialog,
    pub(crate) states: DialogStateReceiver,
    pub(crate) result: rsipstack::platform::JoinHandle<InviteAsyncResult>,
}

impl SipTrunk {
    pub(crate) async fn run(
        listen: ListenSettings,
        settings: TrunkSettings,
    ) -> Result<(Self, mpsc::UnboundedReceiver<InboundInvite>)> {
        let cancel = CancellationToken::new();
        let transport_layer = TransportLayer::new(cancel.child_token());
        let tls_config = TlsConfig {
            cert: Some(listen.certificate),
            key: Some(listen.private_key),
            ca_certs: Some(settings.ca_certificates.clone()),
            ..TlsConfig::default()
        };
        let listener =
            TlsListenerConnection::new(listen.address, listen.public_address, tls_config.clone())
                .await
                .context("open the SIP TLS listener")?;
        transport_layer.add_transport(listener.into());
        transport_layer.set_tls_config(tls_config);
        Ok(Self::start(transport_layer, cancel, settings))
    }

    fn start(
        transport_layer: TransportLayer,
        cancel: CancellationToken,
        settings: TrunkSettings,
    ) -> (Self, mpsc::UnboundedReceiver<InboundInvite>) {
        let signalling_addresses: Arc<[AddressRange]> = settings.signalling_addresses.into();
        let allowed = signalling_addresses.clone();
        transport_layer.set_whitelist(move |address: IpAddr| {
            std::future::ready(is_signalling_address(&allowed, address))
        });
        let endpoint = EndpointBuilder::new()
            .with_user_agent(USER_AGENT)
            .with_transport_layer(transport_layer)
            .with_cancel_token(cancel.child_token())
            .build();
        let mut incoming = endpoint
            .incoming_transactions()
            .expect("a new endpoint hands out its transactions once");
        let dialog_layer = Arc::new(DialogLayer::new(endpoint.inner.clone()));
        let router = dialog_layer.clone();
        let (invite_sender, invite_receiver) = mpsc::unbounded_channel();
        let request_task = tokio::spawn(async move {
            while let Some(mut transaction) = incoming.recv().await {
                let result = match router.match_dialog(&transaction) {
                    // A re-INVITE waits for the call's answer and its ACK, so
                    // each in-dialog request runs in its own task.
                    Some(mut dialog) => {
                        tokio::spawn(async move {
                            if let Err(error) = dialog.handle(&mut transaction).await {
                                tracing::warn!(%error, "SIP request not handled");
                            }
                        });
                        Ok(())
                    }
                    None if transaction.original.method == Method::Invite => {
                        receive_invite(&router, &signalling_addresses, transaction, &invite_sender)
                            .map_err(|error| *error)
                    }
                    None => {
                        reply_in_own_task(
                            transaction,
                            StatusCode::CallTransactionDoesNotExist,
                            Vec::new(),
                        );
                        Ok(())
                    }
                };
                if let Err(error) = result {
                    tracing::warn!(%error, "SIP request not handled");
                }
            }
        });
        let endpoint_task = tokio::spawn(async move { endpoint.serve().await });
        let trunk = Self {
            dialog_layer,
            host: settings.host,
            credential: settings.credential.map(|(username, password)| Credential {
                username,
                password,
                realm: None,
                auth_username: None,
            }),
            cancel,
            _endpoint_task: endpoint_task,
            _request_task: request_task,
        };
        (trunk, invite_receiver)
    }

    pub(crate) fn invite(
        &self,
        call_id: &str,
        from: &str,
        to: &str,
        offer: String,
    ) -> Result<OutboundInvite> {
        let option = InviteOption {
            call_id: Some(call_id.to_string()),
            caller: self.uri(from)?,
            callee: self.uri(to)?,
            contact: Uri::try_from("sip:sip-gateway@0.0.0.0")
                .map_err(|error| anyhow!("{error}"))?,
            content_type: Some("application/sdp".to_string()),
            offer: Some(offer.into_bytes()),
            credential: self.credential.clone(),
            headers: Some(invite_headers()),
            ..InviteOption::default()
        };
        let (states_sender, states) = self.dialog_layer.new_dialog_state_channel();
        let (dialog, result) = self
            .dialog_layer
            .do_invite_async(option, states_sender)
            .context("send INVITE")?;
        Ok(OutboundInvite {
            dialog,
            states,
            result,
        })
    }

    /// Forgets a dialog that has ended; the dialog layer keeps a confirmed
    /// one until it is removed.
    pub(crate) fn remove_dialog(&self, id: &DialogId) {
        self.dialog_layer.remove_dialog(id);
    }

    fn uri(&self, user: &str) -> Result<Uri> {
        Uri::try_from(format!("sip:{user}@{};transport=tls", self.host).as_str())
            .map_err(|error| anyhow!("SIP URI for {user}: {error}"))
    }
}

/// Not async: a peer that does not read its answer must not stop the loop that
/// takes every request.
fn receive_invite(
    router: &DialogLayer,
    signalling_addresses: &[AddressRange],
    mut transaction: Transaction,
    invite_sender: &mpsc::UnboundedSender<InboundInvite>,
) -> Result<(), Box<rsipstack::Error>> {
    let source = transaction
        .connection
        .as_ref()
        .and_then(|connection| connection.get_remote_addr())
        .and_then(|address| address.get_socketaddr().ok())
        .map(|address| address.ip());
    // The listener refuses other peers, but not on a connection the gateway
    // opened.
    if !source.is_some_and(|source| is_signalling_address(signalling_addresses, source)) {
        tracing::warn!(remote_address = ?source, "INVITE from outside the trunk refused");
        reply_in_own_task(transaction, StatusCode::Forbidden, Vec::new());
        return Ok(());
    }
    let request = &transaction.original;
    let sip_call_id = request
        .call_id_header()
        .map(|call_id| call_id.value().to_string())
        .unwrap_or_default();
    let Some(to) = request.uri.user().map(str::to_string) else {
        reply_in_own_task(transaction, StatusCode::NotFound, Vec::new());
        return Ok(());
    };
    let from = request
        .from_header()
        .ok()
        .and_then(|from| from.uri().ok())
        .and_then(|uri| uri.user().map(str::to_string))
        .unwrap_or_else(|| "anonymous".to_string());
    let offer = String::from_utf8_lossy(&request.body).into_owned();
    tracing::info!(sip_call_id, remote_address = ?source, "INVITE received");
    let timer = match SessionTimer::for_invite(&request.headers) {
        InviteTimer::None => None,
        InviteTimer::Accepted(timer) => Some(timer),
        InviteTimer::TooShort => {
            tracing::info!(sip_call_id, sip_status = 422, "INVITE final response sent");
            reply_in_own_task(
                transaction,
                StatusCode::SessionIntervalTooSmall,
                vec![min_se()],
            );
            return Ok(());
        }
    };
    let (states_sender, states) = router.new_dialog_state_channel();
    let dialog = router.get_or_create_server_invite(&transaction, states_sender, None, None)?;
    let mut handler = dialog.clone();
    tokio::spawn(async move {
        if let Err(error) = handler.handle(&mut transaction).await {
            tracing::warn!(%error, "INVITE transaction failed");
        }
    });
    let _ = invite_sender.send(InboundInvite {
        dialog,
        states,
        from,
        to,
        offer,
        timer,
    });
    Ok(())
}

fn is_signalling_address(signalling_addresses: &[AddressRange], address: IpAddr) -> bool {
    signalling_addresses
        .iter()
        .any(|range| range.contains(address))
}

/// A reply lasts as long as its peer does not read, so the loop that takes
/// every request must not wait for one.
fn reply_in_own_task(mut transaction: Transaction, status: StatusCode, headers: Vec<Header>) {
    tokio::spawn(async move {
        if let Err(error) = transaction.reply_with(status, headers, None).await {
            tracing::warn!(%error, "SIP request not handled");
        }
    });
}

pub(crate) fn sdp_content_type() -> Vec<Header> {
    vec![Header::ContentType("application/sdp".into())]
}

impl Drop for SipTrunk {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Progress {
    Ringing(u16),
    /// The 2xx, its SDP answer and the session timer it settles; for an
    /// inbound call, the ACK to the gateway's 2xx.
    Answered {
        answer: String,
        timer: Option<SessionTimer>,
    },
    Ended,
    Other,
}

pub(crate) fn progress(state: &DialogState) -> Progress {
    match state {
        DialogState::Early(_, response) if matches!(response.status_code.code(), 180 | 183) => {
            Progress::Ringing(response.status_code.code())
        }
        DialogState::Confirmed(_, response) => Progress::Answered {
            answer: String::from_utf8_lossy(&response.body).into_owned(),
            timer: SessionTimer::from_answer(&response.headers),
        },
        DialogState::Terminated(..) => Progress::Ended,
        _ => Progress::Other,
    }
}

#[cfg(test)]
mod tests {
    use std::{future::Future, time::Duration};

    use rsipstack::transport::{SipAddr, SipConnection, tls::TlsConnection, udp::UdpConnection};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpSocket, TcpStream},
    };
    use tokio_rustls::{
        TlsAcceptor, TlsConnector,
        client::TlsStream,
        rustls::{
            ClientConfig, RootCertStore, ServerConfig,
            crypto::aws_lc_rs,
            pki_types::{CertificateDer, PrivateKeyDer, ServerName},
        },
    };

    use super::*;

    struct Gateway {
        peers: Vec<TlsStream<TcpStream>>,
        invites: mpsc::UnboundedReceiver<InboundInvite>,
        _trunk: SipTrunk,
    }

    /// A trunk serving `PEERS` connections that the test accepts itself: the
    /// SIP library's listener binds on its own and does not report a port 0.
    async fn gateway<const PEERS: usize>(signalling_addresses: &str) -> Gateway {
        let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let certificate: CertificateDer<'static> = key.cert.der().clone();
        let provider = Arc::new(aws_lc_rs::default_provider());
        let server = ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.clone()],
                PrivateKeyDer::Pkcs8(key.signing_key.serialize_der().into()),
            )
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server));
        let mut roots = RootCertStore::empty();
        roots.add(certificate).unwrap();
        let client = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(client));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let sip_address = |address: SocketAddr| SipAddr {
            r#type: Some(rsipstack::sip::transport::Transport::Tls),
            addr: address.into(),
        };
        let cancel = CancellationToken::new();
        let transport_layer = TransportLayer::new(cancel.child_token());
        let mut peers = Vec::new();
        for _ in 0..PEERS {
            let socket = TcpSocket::new_v4().unwrap();
            // Little room for unread replies, so the gateway's writes to a
            // peer that does not read block soon.
            socket.set_recv_buffer_size(4096).unwrap();
            let (stream, accepted) =
                within(async { tokio::join!(socket.connect(address), listener.accept()) }).await;
            let (accepted, remote) = accepted.unwrap();
            let (peer, accepted) = within(async {
                tokio::join!(
                    connector.connect(ServerName::try_from("localhost").unwrap(), stream.unwrap()),
                    acceptor.accept(accepted)
                )
            })
            .await;
            let connection = TlsConnection::from_server_stream(
                accepted.unwrap(),
                sip_address(address),
                sip_address(remote),
                Some(cancel.child_token()),
            )
            .await
            .unwrap();
            transport_layer
                .inner
                .serve_connection(SipConnection::Tls(connection));
            peers.push(peer.unwrap());
        }
        let (trunk, invites) =
            SipTrunk::start(transport_layer, cancel, settings(signalling_addresses));
        Gateway {
            peers,
            invites,
            _trunk: trunk,
        }
    }

    fn settings(signalling_addresses: &str) -> TrunkSettings {
        TrunkSettings {
            host: "localhost:5061".to_string(),
            ca_certificates: Vec::new(),
            credential: None,
            signalling_addresses: parse_ranges(signalling_addresses).unwrap(),
        }
    }

    /// Bounds a wait so that a broken gateway fails the test instead of hanging it.
    async fn within<T>(future: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(20), future)
            .await
            .expect("the gateway did not react")
    }

    fn request(method: &str, call: &str, caller: &str) -> Vec<u8> {
        format!(
            "{method} sip:+81300000000@localhost SIP/2.0\r\n\
             Via: SIP/2.0/TLS 127.0.0.1:5061;branch=z9hG4bK-{call}\r\n\
             Max-Forwards: 70\r\n\
             From: \"{caller}\" <sip:+819000000000@localhost>;tag=from-{call}\r\n\
             To: <sip:+81300000000@localhost>\r\n\
             Call-ID: {call}\r\n\
             CSeq: 1 {method}\r\n\
             Contact: <sip:+819000000000@127.0.0.1:5061;transport=tls>\r\n\
             Content-Length: 0\r\n\r\n"
        )
        .into_bytes()
    }

    /// The first bytes the gateway answers with.
    async fn answer(stream: &mut TlsStream<TcpStream>) -> String {
        let mut buffer = [0; 1024];
        let length = within(stream.read(&mut buffer)).await.unwrap();
        String::from_utf8_lossy(&buffer[..length]).into_owned()
    }

    #[test]
    fn only_the_trunks_ranges_are_signalling_addresses() {
        // Arrange
        let ranges = parse_ranges("192.0.2.0/24").unwrap();

        // Act
        let trunk = is_signalling_address(&ranges, "192.0.2.7".parse().unwrap());
        let outsider = is_signalling_address(&ranges, "127.0.0.1".parse().unwrap());

        // Assert
        assert!(trunk);
        assert!(!outsider);
    }

    #[tokio::test]
    async fn the_listener_ignores_peers_outside_the_signalling_addresses() {
        // Arrange: one socket, which takes its packets in order. UDP, because
        // the library's TLS listener does not report a port 0.
        let cancel = CancellationToken::new();
        let transport_layer = TransportLayer::new(cancel.child_token());
        let any = "[::]:0".parse().unwrap();
        let listener = UdpConnection::create_connection(any, None, Some(cancel.child_token()))
            .await
            .unwrap();
        let port = listener.get_addr().get_socketaddr().unwrap().port();
        transport_layer.add_transport(listener.into());
        let (_trunk, mut invites) =
            SipTrunk::start(transport_layer, cancel, settings("127.0.0.0/8"));
        let outsider = std::net::UdpSocket::bind("[::1]:0").unwrap();
        let trunk_peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();

        // Act: a keepalive is answered before the next packet is taken
        outsider.send_to(b"\r\n\r\n", ("::1", port)).unwrap();
        trunk_peer
            .send_to(
                &request("INVITE", "trunk-call", "caller"),
                ("127.0.0.1", port),
            )
            .unwrap();
        within(invites.recv()).await.unwrap();

        // Assert
        outsider.set_nonblocking(true).unwrap();
        let answer = outsider.recv(&mut [0; 16]);
        assert_eq!(answer.unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }

    #[tokio::test]
    async fn an_invite_from_outside_the_signalling_addresses_is_forbidden() {
        // Arrange
        let mut gateway = gateway::<1>("192.0.2.0/24").await;

        // Act
        gateway.peers[0]
            .write_all(&request("INVITE", "outsider", "outsider"))
            .await
            .unwrap();
        let answer = answer(&mut gateway.peers[0]).await;

        // Assert
        assert!(answer.starts_with("SIP/2.0 403"), "{answer}");
        assert!(gateway.invites.try_recv().is_err());
    }

    #[tokio::test]
    async fn an_invite_from_a_signalling_address_is_delivered() {
        // Arrange
        let mut gateway = gateway::<1>("127.0.0.0/8").await;

        // Act
        gateway.peers[0]
            .write_all(&request("INVITE", "trunk-call", "caller"))
            .await
            .unwrap();

        // Assert
        let invite = within(gateway.invites.recv()).await.unwrap();
        assert_eq!(invite.to, "+81300000000");
    }

    #[tokio::test]
    async fn a_peer_that_never_reads_does_not_stop_the_answers_to_others() {
        // Arrange: replies echo the From header, 16 MB of them in total, far
        // more than the socket buffers between the gateway and this peer hold.
        let mut gateway = gateway::<2>("127.0.0.0/8").await;
        let [silent, other] = &mut gateway.peers[..] else {
            unreachable!("the gateway has two peers");
        };
        let caller = "a".repeat(8 * 1024);
        for index in 0..2000 {
            within(silent.write_all(&request("OPTIONS", &format!("flood-{index}"), &caller)))
                .await
                .unwrap();
        }
        within(silent.flush()).await.unwrap();

        // Act
        other
            .write_all(&request("OPTIONS", "other", "other"))
            .await
            .unwrap();

        // Assert
        let answer = answer(other).await;
        assert!(answer.starts_with("SIP/2.0 481"), "{answer}");
    }
}
