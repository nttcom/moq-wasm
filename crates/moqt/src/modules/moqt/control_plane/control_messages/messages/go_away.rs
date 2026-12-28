#[derive(Debug, Clone, PartialEq)]
pub struct GoAway {
    /// Empty means the peer should reuse the current session URI.
    pub new_session_uri: String,
}

impl GoAway {
    pub fn new(new_session_uri: String) -> Self {
        Self { new_session_uri }
    }
}
