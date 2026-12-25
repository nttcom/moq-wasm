//! The WebSocket subprotocol (Sec-WebSocket-Protocol) of a QMux session.
//! draft-lcurley-qmux-websocket-00 §5 carries the application ALPN; this is
//! the form moq-dev's qmux implementations use, `qmux-02.<alpn>`, with the
//! bare `qmux-02` for a session without an application protocol.

const QMUX_VERSION: &str = "qmux-02";

pub(crate) fn subprotocol_for(alpn: Option<&str>) -> String {
    match alpn {
        Some(alpn) => format!("{QMUX_VERSION}.{alpn}"),
        None => QMUX_VERSION.to_string(),
    }
}

pub(crate) fn alpn_of(subprotocol: &str) -> Option<Option<&str>> {
    if subprotocol == QMUX_VERSION {
        return Some(None);
    }
    subprotocol
        .strip_prefix(QMUX_VERSION)
        .and_then(|rest| rest.strip_prefix('.'))
        .filter(|alpn| !alpn.is_empty())
        .map(Some)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn offered(header: &str) -> Vec<String> {
    header
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_subprotocol_names_the_qmux_draft_and_the_alpn() {
        // Act / Assert
        assert_eq!(subprotocol_for(Some("moqt-18")), "qmux-02.moqt-18");
        assert_eq!(subprotocol_for(None), "qmux-02");
    }

    #[test]
    fn the_alpn_is_read_back_from_both_forms() {
        // Act / Assert
        assert_eq!(alpn_of("qmux-02.moqt-18"), Some(Some("moqt-18")));
        assert_eq!(alpn_of("qmux-02"), Some(None));
        assert_eq!(alpn_of("qmux-02."), None);
        assert_eq!(alpn_of("qmux-01.moqt-18"), None);
        assert_eq!(alpn_of("moqt-18"), None);
    }

    #[test]
    fn a_header_value_lists_subprotocols_in_offer_order() {
        // Act
        let offered = offered("qmux-02.moqt-18, qmux-02 ,,qmux-01");

        // Assert
        assert_eq!(offered, ["qmux-02.moqt-18", "qmux-02", "qmux-01"]);
    }
}
