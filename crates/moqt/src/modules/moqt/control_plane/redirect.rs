use crate::modules::moqt::names::{TrackName, TrackNamespace};

/// Where a REDIRECT sends a request (draft-ietf-moq-transport-18 §10.6.1):
/// the requester should connect to `connect_uri` and send the request again
/// for the Full Track Name given.
///
/// A handler's `redirect` answers INTERNAL_ERROR instead on draft-14, which
/// has no REDIRECT. It does so too, and returns
/// `TransportSendError::Unencodable`, for a redirect the requester would close
/// the session over or one too long to encode.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Redirect {
    /// The URI to connect to; when empty the requester should use the
    /// current session's. Only a server names one: a server receiving one
    /// closes the session.
    pub connect_uri: String,
    /// The Track Namespace fields of the request to send instead. Empty
    /// along with `track_name` means the original request's Full Track Name.
    pub track_namespace: TrackNamespace,
    /// Always empty for a namespace-scoped request (PUBLISH_NAMESPACE,
    /// SUBSCRIBE_NAMESPACE): its receiver closes the session otherwise.
    pub track_name: TrackName,
}

impl Redirect {
    /// Why the receiver of this Redirect closes the session with
    /// PROTOCOL_VIOLATION (§10.6.1), or `None` when it does not.
    pub(crate) fn violation(
        &self,
        to_server: bool,
        namespace_scoped: bool,
    ) -> Option<&'static str> {
        if to_server && !self.connect_uri.is_empty() {
            return Some("Redirect sent to a server carries a Connect URI");
        }
        if namespace_scoped && !self.track_name.as_bytes().is_empty() {
            return Some("Redirect for a namespace-scoped request carries a Track Name");
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{Redirect, TrackName, TrackNamespace};

    fn redirect(connect_uri: &str, track_name: &str) -> Redirect {
        Redirect {
            connect_uri: connect_uri.to_string(),
            track_namespace: TrackNamespace::from(["room"]),
            track_name: TrackName::from(track_name),
        }
    }

    #[test]
    fn a_connect_uri_breaks_the_rule_only_toward_a_server() {
        // Arrange
        let redirect = redirect("moqt://relay-b.example", "");

        // Act / Assert
        assert!(redirect.violation(true, false).is_some());
        assert_eq!(redirect.violation(false, false), None);
    }

    #[test]
    fn a_track_name_breaks_the_rule_only_for_a_namespace_scoped_request() {
        // Arrange
        let redirect = redirect("", "video");

        // Act / Assert
        assert!(redirect.violation(false, true).is_some());
        assert_eq!(redirect.violation(true, false), None);
    }

    #[test]
    fn an_empty_redirect_is_valid_everywhere() {
        // Arrange
        let redirect = Redirect::default();

        // Act / Assert
        assert_eq!(redirect.violation(true, true), None);
    }
}
