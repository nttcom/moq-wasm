use crate::modules::domain::session_id::SessionId;

/// Which publisher an upstream SUBSCRIBE goes to, known before the session to
/// a relay is dialed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PublisherId {
    Session(SessionId),
    Relay(String),
}
