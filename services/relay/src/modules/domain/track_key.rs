pub(crate) use moqt::{TrackName, TrackNamespace};

/// A SUBSCRIBE_NAMESPACE prefix: the leading fields of the namespaces it
/// covers (draft-18 §10.18).
pub(crate) type TrackNamespacePrefix = TrackNamespace;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct TrackKey {
    pub(crate) track_namespace: TrackNamespace,
    pub(crate) track_name: TrackName,
}

impl TrackKey {
    pub(crate) fn new(
        track_namespace: impl Into<TrackNamespace>,
        track_name: impl Into<TrackName>,
    ) -> Self {
        Self {
            track_namespace: track_namespace.into(),
            track_name: track_name.into(),
        }
    }
}

/// The Full Track Name in the draft-18 §1.5 form, `--` between the namespace
/// and the name.
impl std::fmt::Display for TrackKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}--{}", self.track_namespace, self.track_name)
    }
}

#[cfg(test)]
mod tests {
    use super::TrackKey;

    #[test]
    fn a_track_key_prints_in_the_draft_18_form() {
        // Arrange
        let key = TrackKey::new(["example.net", "team2"], "report");

        // Act / Assert
        assert_eq!(key.to_string(), "example.2enet-team2--report");
    }
}
