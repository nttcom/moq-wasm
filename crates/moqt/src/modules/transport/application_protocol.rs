use crate::modules::transport::qmux::subprotocol;

/// The application protocols an endpoint offers or accepts, most preferred
/// first: each names a raw QUIC ALPN, a WebTransport subprotocol and the
/// MoQT half of a WebSocket one.
#[derive(Clone, Debug)]
pub(crate) struct ApplicationProtocols(pub(crate) Vec<&'static str>);

impl ApplicationProtocols {
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn quic_alpn_list(&self) -> Vec<Vec<u8>> {
        self.0.iter().map(|alpn| alpn.as_bytes().to_vec()).collect()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn select_web_transport(&self, offered: &[String]) -> Option<&'static str> {
        self.0
            .iter()
            .copied()
            .find(|protocol| offered.iter().any(|offered| offered == protocol))
    }

    pub(crate) fn web_socket_subprotocols(&self) -> Vec<String> {
        self.0
            .iter()
            .map(|alpn| subprotocol::subprotocol_for(Some(alpn)))
            .chain(std::iter::once(subprotocol::subprotocol_for(None)))
            .collect()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn select_web_socket(&self, offered: &[String]) -> Option<String> {
        self.web_socket_subprotocols()
            .into_iter()
            .find(|protocol| offered.contains(protocol))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NegotiatedProtocol {
    // wasm32 has no raw QUIC transport.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    Quic {
        alpn: String,
    },
    WebTransport {
        protocol: Option<String>,
    },
    WebSocket {
        alpn: Option<String>,
    },
}

impl NegotiatedProtocol {
    pub(crate) fn transport_name(&self) -> &'static str {
        match self {
            Self::Quic { .. } => "QUIC",
            Self::WebTransport { .. } => "WebTransport",
            Self::WebSocket { .. } => "WebSocket",
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::ApplicationProtocols;

    fn protocols() -> ApplicationProtocols {
        ApplicationProtocols(vec!["moqt-b", "moqt-a"])
    }

    #[test]
    fn the_server_preference_decides_among_offered_subprotocols() {
        // Act
        let selected = protocols().select_web_transport(&["moqt-a".into(), "moqt-b".into()]);

        // Assert
        assert_eq!(selected, Some("moqt-b"));
    }

    #[test]
    fn web_socket_subprotocols_pair_qmux_with_each_alpn_and_prefer_the_alpn_form() {
        // Arrange
        let protocols = ApplicationProtocols(vec!["moqt-a"]);

        // Act
        let offered = protocols.web_socket_subprotocols();
        let selected = protocols.select_web_socket(&["qmux-02".into(), "qmux-02.moqt-a".into()]);
        let none = protocols.select_web_socket(&["qmux-01.moqt-a".into()]);

        // Assert
        assert_eq!(offered, ["qmux-02.moqt-a", "qmux-02"]);
        assert_eq!(selected.as_deref(), Some("qmux-02.moqt-a"));
        assert_eq!(none, None);
    }

    #[test]
    fn no_subprotocol_is_selected_when_none_is_shared() {
        // Act
        let selected = protocols().select_web_transport(&["moqt-c".into()]);

        // Assert
        assert_eq!(selected, None);
    }
}
