use std::net::{IpAddr, SocketAddr};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransportAddresses {
    pub remote: Option<SocketAddr>,
    pub local_ip: Option<IpAddr>,
}

#[cfg(not(target_arch = "wasm32"))]
impl From<&quinn::Connection> for TransportAddresses {
    fn from(connection: &quinn::Connection) -> Self {
        Self {
            remote: Some(canonical_address(connection.remote_address())),
            local_ip: connection.local_ip().map(|ip| ip.to_canonical()),
        }
    }
}

/// Keeps the scope and flow info of a native IPv6 address; only an
/// IPv4-mapped address changes, to the IPv4 address it carries.
#[cfg(not(target_arch = "wasm32"))]
fn canonical_address(address: SocketAddr) -> SocketAddr {
    let canonical = address.ip().to_canonical();
    if canonical == address.ip() {
        address
    } else {
        SocketAddr::new(canonical, address.port())
    }
}
