use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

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
    /// time an IPv6 address is dialled.
    pub(crate) async fn endpoint_for(
        &self,
        address: SocketAddr,
    ) -> anyhow::Result<&quinn::Endpoint> {
        if address.is_ipv4() {
            return Ok(&self.ipv4);
        }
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

fn bind(address: IpAddr) -> anyhow::Result<quinn::Endpoint> {
    Ok(quinn::Endpoint::client(SocketAddr::new(address, 0))?)
}
