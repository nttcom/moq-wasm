use std::{io, net::SocketAddr};

use socket2::{Domain, Protocol, SockRef, Socket, Type};

/// Datagrams that arrive while the socket's buffer is full are dropped, and Linux's default holds
/// only about 200 KB. The OS may grant less than this: Linux caps it at `net.core.rmem_max`.
const RECEIVE_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// The receive buffer the OS gives `socket`. Linux reports twice what it granted
/// (socket(7)).
fn granted_receive_buffer(socket: SockRef<'_>) -> io::Result<usize> {
    let reported = socket.recv_buffer_size()?;
    Ok(if cfg!(any(target_os = "linux", target_os = "android")) {
        reported / 2
    } else {
        reported
    })
}

/// `quinn::Endpoint::server` (with a `server_config`) or `::client` (without, IPv4 only) on a
/// socket that asked for [`RECEIVE_BUFFER_BYTES`].
pub(crate) fn bind_udp_endpoint(
    address: SocketAddr,
    server_config: Option<quinn::ServerConfig>,
) -> io::Result<quinn::Endpoint> {
    let socket = Socket::new(
        Domain::for_address(address),
        Type::DGRAM,
        Some(Protocol::UDP),
    )?;
    // Asking for less than the default would shrink the buffer.
    if granted_receive_buffer(SockRef::from(&socket))? < RECEIVE_BUFFER_BYTES
        && let Err(error) = socket.set_recv_buffer_size(RECEIVE_BUFFER_BYTES)
    {
        tracing::debug!(%error, "UDP receive buffer request refused");
    }
    socket.bind(&address.into())?;
    let receive_buffer_bytes = granted_receive_buffer(SockRef::from(&socket))?;
    tracing::debug!(receive_buffer_bytes, "UDP socket bound");
    let accepts = server_config.is_some();
    let runtime =
        quinn::default_runtime().ok_or_else(|| io::Error::other("no async runtime found"))?;
    let endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        server_config,
        socket.into(),
        runtime,
    )?;
    if accepts && receive_buffer_bytes < RECEIVE_BUFFER_BYTES {
        tracing::warn!(
            receive_buffer_bytes,
            listen_address = %endpoint.local_addr()?,
            "UDP receive buffer smaller than requested"
        );
    }
    Ok(endpoint)
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, UdpSocket};

    use socket2::SockRef;

    use super::{RECEIVE_BUFFER_BYTES, granted_receive_buffer};
    use crate::modules::{
        moqt::version::{DEFAULT_VERSIONS, application_protocols},
        test_support::{capture_telemetry, connect_transports},
    };

    #[test]
    fn reports_the_receive_buffer_the_os_granted() {
        // Arrange: a size below every system's cap
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        SockRef::from(&socket)
            .set_recv_buffer_size(64 * 1024)
            .unwrap();

        // Act
        let granted = granted_receive_buffer(SockRef::from(&socket)).unwrap();

        // Assert
        assert_eq!(granted, 64 * 1024);
    }

    #[tokio::test]
    async fn both_endpoints_of_a_connection_get_a_larger_receive_buffer_than_the_default() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let plain = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let default_bytes = granted_receive_buffer(SockRef::from(&plain)).unwrap();
        let protocols = application_protocols(DEFAULT_VERSIONS).unwrap();

        // Act
        connect_transports(
            "udp-receive-buffer",
            "moqt",
            "",
            protocols.clone(),
            protocols,
        )
        .await;

        // Assert: Linux grants a capped request; other systems may refuse it and keep the default
        let granted: Vec<usize> = telemetry
            .events("UDP socket bound")
            .iter()
            .map(|event| {
                event
                    .field("receive_buffer_bytes")
                    .unwrap()
                    .parse()
                    .unwrap()
            })
            .collect();
        assert!(granted.len() >= 2, "server and client: {granted:?}");
        for bytes in granted {
            if cfg!(target_os = "linux") {
                assert!(bytes > default_bytes, "{bytes} <= {default_bytes}");
            } else {
                assert!(bytes >= default_bytes, "{bytes} < {default_bytes}");
            }
        }
    }

    #[tokio::test]
    async fn only_a_server_warns_about_a_buffer_the_os_capped() {
        // Arrange
        let (telemetry, _guard) = capture_telemetry();
        let protocols = application_protocols(DEFAULT_VERSIONS).unwrap();

        // Act
        connect_transports(
            "udp-buffer-warning",
            "moqt",
            "",
            protocols.clone(),
            protocols,
        )
        .await;

        // Assert: whether the OS caps the request depends on the host
        let capped = telemetry.events("UDP socket bound").iter().any(|event| {
            let granted = event.field("receive_buffer_bytes").unwrap();
            granted.parse::<usize>().unwrap() < RECEIVE_BUFFER_BYTES
        });
        let warnings = telemetry.events("UDP receive buffer smaller than requested");
        assert_eq!(warnings.len(), usize::from(capped));
    }
}
