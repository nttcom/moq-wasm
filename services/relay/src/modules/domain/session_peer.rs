#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionPeer {
    Client,
    Relay,
}

impl SessionPeer {
    /// Whether a publisher of this kind serves a subscriber of kind
    /// `subscriber` (split horizon: a relay is served by a client's only).
    pub(crate) fn serves(self, subscriber: SessionPeer) -> bool {
        self == Self::Client || subscriber == Self::Client
    }

    pub(crate) fn kind(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Relay => "relay",
        }
    }
}
