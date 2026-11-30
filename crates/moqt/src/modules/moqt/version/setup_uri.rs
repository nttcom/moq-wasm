//! The PATH and AUTHORITY a client states in its setup over native QUIC
//! (draft-14 §9.3.2.1–§9.3.2.2, draft-18 §10.3.1.1–§10.3.1.2).
//!
//! The server serves every authority and path, so only their use and syntax
//! are checked.

use super::Version;
use crate::modules::{
    executor,
    moqt::{
        control_plane::constants::TerminationErrorCode,
        domains::session_creator::CLOSE_REASON_TIMEOUT,
    },
    transport::{application_protocol::NegotiatedProtocol, transport_connection::BoxedConnection},
};

/// A setup whose PATH or AUTHORITY closes the session.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub(crate) struct SetupViolation {
    code: TerminationErrorCode,
    reason: &'static str,
}

impl SetupViolation {
    /// Closes the session with the violation's code and returns it as the
    /// setup's error.
    pub(crate) async fn close(
        self,
        transport_connection: &BoxedConnection,
        version: Version,
    ) -> anyhow::Error {
        transport_connection.close(version.termination_code(self.code), self.reason);
        // WebTransport sends the code only while the connection outlives the
        // close, as in `Handshake::reject`.
        let _closed = executor::timeout(CLOSE_REASON_TIMEOUT, transport_connection.closed()).await;
        self.into()
    }
}

/// Checks the AUTHORITY and PATH of a client's setup: WebTransport carries
/// them in its CONNECT request instead, and native QUIC needs RFC 3986 syntax.
pub(crate) fn check_client_setup(
    protocol: &NegotiatedProtocol,
    authority: Option<&str>,
    path: Option<&str>,
) -> Result<(), SetupViolation> {
    if matches!(protocol, NegotiatedProtocol::WebTransport { .. }) {
        return check_absent(
            authority,
            path,
            ["AUTHORITY over WebTransport", "PATH over WebTransport"],
        );
    }
    if authority.is_some_and(|authority| !is_authority(authority)) {
        return Err(SetupViolation {
            code: TerminationErrorCode::MalformedAuthority,
            reason: "AUTHORITY is not a URI authority",
        });
    }
    if path.is_some_and(|path| !is_path_and_query(path)) {
        return Err(SetupViolation {
            code: TerminationErrorCode::MalformedPath,
            reason: "PATH is not a URI path-abempty and query",
        });
    }
    Ok(())
}

/// Checks that a server's setup has no AUTHORITY or PATH.
pub(crate) fn check_server_setup(
    authority: Option<&str>,
    path: Option<&str>,
) -> Result<(), SetupViolation> {
    check_absent(
        authority,
        path,
        ["AUTHORITY from the server", "PATH from the server"],
    )
}

fn check_absent(
    authority: Option<&str>,
    path: Option<&str>,
    [authority_reason, path_reason]: [&'static str; 2],
) -> Result<(), SetupViolation> {
    if authority.is_some() {
        return Err(SetupViolation {
            code: TerminationErrorCode::InvalidAuthority,
            reason: authority_reason,
        });
    }
    if path.is_some() {
        return Err(SetupViolation {
            code: TerminationErrorCode::InvalidPath,
            reason: path_reason,
        });
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
/// Percent-encodes the bytes of a URL's authority that RFC 3986 does not
/// allow there, which a WHATWG URL keeps (such as `{` in a host).
pub(crate) fn escape_authority(authority: &str) -> String {
    escape(authority, |byte| {
        is_sub_delim_or_unreserved(byte) || matches!(byte, b':' | b'@' | b'[' | b']')
    })
}

#[cfg(not(target_arch = "wasm32"))]
/// Percent-encodes the bytes of a URL's path and query that RFC 3986 does
/// not allow there, which a WHATWG URL keeps (such as `|` or a stray `%`).
pub(crate) fn escape_path_and_query(path: &str) -> String {
    escape(path, |byte| is_pchar(byte) || matches!(byte, b'/' | b'?'))
}

#[cfg(not(target_arch = "wasm32"))]
fn escape(value: &str, allowed: impl Fn(u8) -> bool) -> String {
    let bytes = value.as_bytes();
    let mut escaped = String::with_capacity(value.len());
    for (index, &byte) in bytes.iter().enumerate() {
        let starts_triplet = byte == b'%'
            && bytes
                .get(index + 1..index + 3)
                .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit));
        if starts_triplet || (byte != b'%' && allowed(byte)) {
            escaped.push(char::from(byte));
        } else {
            escaped.push_str(&format!("%{byte:02X}"));
        }
    }
    escaped
}

/// RFC 3986 `authority = [ userinfo "@" ] host [ ":" port ]` with a
/// non-empty host (draft-18 §3.1.1).
fn is_authority(authority: &str) -> bool {
    let (userinfo, host_port) = match authority.split_once('@') {
        Some((userinfo, host_port)) => (userinfo, host_port),
        None => ("", authority),
    };
    if !is_made_of(userinfo, |byte| {
        is_sub_delim_or_unreserved(byte) || byte == b':'
    }) {
        return false;
    }
    let (host_is_valid, port) = if let Some(literal) = host_port.strip_prefix('[') {
        let Some((literal, rest)) = literal.split_once(']') else {
            return false;
        };
        let port = match rest.strip_prefix(':') {
            Some(port) => port,
            None if rest.is_empty() => "",
            None => return false,
        };
        (is_ip_literal(literal), port)
    } else {
        let (host, port) = host_port.split_once(':').unwrap_or((host_port, ""));
        (
            !host.is_empty() && is_made_of(host, is_sub_delim_or_unreserved),
            port,
        )
    };
    host_is_valid && port.bytes().all(|byte| byte.is_ascii_digit())
}

/// The inside of RFC 3986 `IP-literal`: an IPv6 address or `IPvFuture`.
fn is_ip_literal(literal: &str) -> bool {
    if literal.parse::<std::net::Ipv6Addr>().is_ok() {
        return true;
    }
    let Some(future) = literal.strip_prefix(['v', 'V']) else {
        return false;
    };
    let Some((version, address)) = future.split_once('.') else {
        return false;
    };
    !version.is_empty()
        && version.bytes().all(|byte| byte.is_ascii_hexdigit())
        && !address.is_empty()
        && address
            .bytes()
            .all(|byte| is_unreserved(byte) || is_sub_delim(byte) || byte == b':')
}

/// RFC 3986 `path-abempty [ "?" query ]`.
fn is_path_and_query(value: &str) -> bool {
    let (path, query) = value.split_once('?').unwrap_or((value, ""));
    (path.is_empty() || path.starts_with('/'))
        && is_made_of(path, |byte| is_pchar(byte) || byte == b'/')
        && is_made_of(query, |byte| is_pchar(byte) || byte == b'/' || byte == b'?')
}

/// Whether `value` holds only bytes `allowed` accepts and `pct-encoded`
/// triplets.
fn is_made_of(value: &str, allowed: impl Fn(u8) -> bool) -> bool {
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        let is_valid = if byte == b'%' {
            matches!((bytes.next(), bytes.next()), (Some(high), Some(low)) if high.is_ascii_hexdigit() && low.is_ascii_hexdigit())
        } else {
            allowed(byte)
        };
        if !is_valid {
            return false;
        }
    }
    true
}

fn is_pchar(byte: u8) -> bool {
    is_sub_delim_or_unreserved(byte) || byte == b':' || byte == b'@'
}

fn is_sub_delim_or_unreserved(byte: u8) -> bool {
    is_unreserved(byte) || is_sub_delim(byte)
}

fn is_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

fn is_sub_delim(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'='
    )
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::modules::transport::connect_target::ConnectTarget;

    const QUIC: NegotiatedProtocol = NegotiatedProtocol::Quic {
        alpn: String::new(),
    };
    const WEB_TRANSPORT: NegotiatedProtocol = NegotiatedProtocol::WebTransport { protocol: None };
    const WEB_SOCKET: NegotiatedProtocol = NegotiatedProtocol::WebSocket { alpn: None };

    fn code(result: Result<(), SetupViolation>) -> Option<TerminationErrorCode> {
        result.err().map(|violation| violation.code)
    }

    #[test]
    fn a_native_quic_client_may_state_any_well_formed_authority_and_path() {
        for (authority, path) in [
            (None, None),
            (Some("relay.example:4443"), Some("/moq?room=1")),
            (Some("127.0.0.1:4433"), Some("")),
            (Some("[::1]:4433"), Some("/")),
            (Some("[v1.fe80::a+en1]"), Some("/a%2Fb/;x=1@c:d")),
            (Some("user:pass@relay.example:"), Some("?a=/b?c")),
            (Some("relay%2Eexample"), Some("/%E3%81%82")),
        ] {
            // Act / Assert
            assert_eq!(
                code(check_client_setup(&QUIC, authority, path)),
                None,
                "{authority:?} {path:?}"
            );
        }
    }

    #[test]
    fn a_malformed_authority_closes_with_malformed_authority() {
        for authority in [
            "",
            ":4433",
            "a b",
            "relay.example:44a",
            "relay.example:1:2",
            "[::1",
            "[::1]x",
            "[relay.example]",
            "a@b@c",
            "relay%zz",
            "relay%2",
            "\u{fffd}",
        ] {
            // Act / Assert
            assert_eq!(
                code(check_client_setup(&QUIC, Some(authority), None)),
                Some(TerminationErrorCode::MalformedAuthority),
                "{authority:?}"
            );
        }
    }

    #[test]
    fn a_malformed_path_closes_with_malformed_path() {
        for path in ["moq", "/a b", "/a#b", "/?a#b", "/%2", "/[x]", "\u{fffd}"] {
            // Act / Assert
            assert_eq!(
                code(check_client_setup(&QUIC, Some("relay.example"), Some(path))),
                Some(TerminationErrorCode::MalformedPath),
                "{path:?}"
            );
        }
    }

    #[test]
    fn an_authority_or_path_over_web_transport_closes_as_invalid() {
        // Act / Assert
        assert_eq!(code(check_client_setup(&WEB_TRANSPORT, None, None)), None);
        assert_eq!(
            code(check_client_setup(
                &WEB_TRANSPORT,
                Some("relay.example"),
                None
            )),
            Some(TerminationErrorCode::InvalidAuthority)
        );
        assert_eq!(
            code(check_client_setup(&WEB_TRANSPORT, None, Some("/moq"))),
            Some(TerminationErrorCode::InvalidPath)
        );
    }

    #[test]
    fn qmux_over_web_socket_is_checked_like_native_quic() {
        // Act / Assert
        assert_eq!(
            code(check_client_setup(
                &WEB_SOCKET,
                Some("relay.example"),
                Some("/")
            )),
            None
        );
        assert_eq!(
            code(check_client_setup(&WEB_SOCKET, None, Some("moq"))),
            Some(TerminationErrorCode::MalformedPath)
        );
    }

    #[test]
    fn an_authority_or_path_from_the_server_closes_as_invalid() {
        // Act / Assert
        assert_eq!(code(check_server_setup(None, None)), None);
        assert_eq!(
            code(check_server_setup(Some("relay.example"), None)),
            Some(TerminationErrorCode::InvalidAuthority)
        );
        assert_eq!(
            code(check_server_setup(None, Some("/"))),
            Some(TerminationErrorCode::InvalidPath)
        );
    }

    fn host() -> impl Strategy<Value = String> {
        prop_oneof![
            "[a-z0-9.-]{1,12}",
            "[^/?#@:\\[\\]\\\\ ]{1,8}",
            any::<std::net::Ipv4Addr>().prop_map(|address| address.to_string()),
            any::<std::net::Ipv6Addr>().prop_map(|address| format!("[{address}]")),
        ]
    }

    proptest! {
        /// Every `moqt://` URI the client accepts yields an AUTHORITY and
        /// PATH the server accepts.
        #[test]
        fn the_authority_and_path_of_any_moqt_uri_pass_the_server_check(
            userinfo in proptest::option::of("[^/?#@\\[\\]\\\\]{0,6}"),
            host in host(),
            port in proptest::option::of(prop_oneof![Just(0u16), Just(u16::MAX), any::<u16>()]),
            path in "(/([^?#\\\\]|%[0-9a-fA-F]{2}){0,6}){0,3}",
            query in proptest::option::of("([^#]|%[0-9a-fA-F]{2}){0,8}"),
        ) {
            // Arrange
            let userinfo = userinfo.map(|userinfo| format!("{userinfo}@")).unwrap_or_default();
            let port = port.map(|port| format!(":{port}")).unwrap_or_default();
            let query = query.map(|query| format!("?{query}")).unwrap_or_default();
            let Ok(target) = ConnectTarget::parse(&format!("moqt://{userinfo}{host}{port}{path}{query}")) else {
                return Ok(());
            };
            let (authority, path) = target.quic_uri_parts().unwrap();

            // Act
            let checked = check_client_setup(&QUIC, Some(&authority), Some(&path));

            // Assert
            prop_assert_eq!(checked, Ok(()), "{} {}", authority, path);
        }
    }
}
