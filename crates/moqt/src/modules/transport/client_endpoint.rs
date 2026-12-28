use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

use anyhow::Context;
use tokio::sync::OnceCell;

/// The QUIC sockets of one native client: an IPv4 socket bound when the
/// client is created, and an IPv6 socket bound on the first IPv6 dial.
pub(crate) struct ClientEndpoint {
    ipv4: quinn::Endpoint,
    ipv6: OnceCell<quinn::Endpoint>,
}

impl ClientEndpoint {
    pub(crate) fn new() -> anyhow::Result<Self> {
        Ok(Self {
            ipv4: bind(Ipv4Addr::UNSPECIFIED.into())?,
            ipv6: OnceCell::new(),
        })
    }

    /// The socket that reaches `address`, binding the IPv6 socket the first
    /// time an IPv6 address is dialled. Fails on an IPv6 address the host has
    /// no route to, which quinn would dial until the handshake times out.
    pub(crate) async fn endpoint_for(
        &self,
        address: SocketAddr,
    ) -> anyhow::Result<&quinn::Endpoint> {
        if address.is_ipv4() {
            return Ok(&self.ipv4);
        }
        check_route(address).with_context(|| format!("no route to {address}"))?;
        self.ipv6
            .get_or_try_init(|| async { bind(Ipv6Addr::UNSPECIFIED.into()) })
            .await
    }

    pub(crate) fn local_addr(&self) -> anyhow::Result<SocketAddr> {
        Ok(self.ipv4.local_addr()?)
    }

    pub(crate) fn local_port(&self) -> anyhow::Result<u16> {
        Ok(self.local_addr()?.port())
    }

    pub(crate) async fn wait_idle(&self) {
        let ipv4 = self.ipv4.wait_idle();
        match self.ipv6.get() {
            Some(ipv6) => {
                tokio::join!(ipv4, ipv6.wait_idle());
            }
            None => ipv4.await,
        }
    }
}

/// Fails when the host has no route to `address`. Sends nothing.
pub(crate) fn check_route(address: SocketAddr) -> std::io::Result<()> {
    let unspecified: IpAddr = match address {
        SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    UdpSocket::bind((unspecified, 0))?.connect(address)
}

fn bind(address: IpAddr) -> anyhow::Result<quinn::Endpoint> {
    Ok(quinn::Endpoint::client(SocketAddr::new(address, 0))?)
}

#[cfg(test)]
mod tests {
    use super::ClientEndpoint;

    #[tokio::test]
    async fn an_ipv6_address_without_a_route_fails_before_the_dial() {
        // Arrange: a link-local address without its interface has no route
        let client = ClientEndpoint::new().unwrap();

        // Act
        let result = client.endpoint_for("[fe80::1]:4433".parse().unwrap()).await;

        // Assert
        let error = result.unwrap_err();
        assert_eq!(error.to_string(), "no route to [fe80::1]:4433");
    }
}
