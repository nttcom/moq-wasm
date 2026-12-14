pub(crate) use moqt::{TrackName, TrackNamespace};

/// A SUBSCRIBE_NAMESPACE prefix: the leading fields of the namespaces it
/// covers (draft-14 §9.28).
pub(crate) type TrackNamespacePrefix = TrackNamespace;

/// `track_namespace` and each of its leading-field prefixes, longest first:
/// the published namespaces a SUBSCRIBE of a track in `track_namespace`
/// matches (Namespace Prefix Matching, draft-18 §9.5, draft-14 §8.4).
pub(crate) fn namespace_and_prefixes(
    track_namespace: &TrackNamespace,
) -> impl Iterator<Item = TrackNamespace> + '_ {
    track_namespace.prefixes()
}

pub(crate) fn namespace_prefixes_overlap(a: &TrackNamespace, b: &TrackNamespace) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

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
    use proptest::prelude::*;

    use super::{TrackKey, TrackNamespace, namespace_and_prefixes, namespace_prefixes_overlap};
    use crate::modules::test_support::ns;

    proptest! {
        #[test]
        fn namespace_and_prefixes_are_its_leading_fields_longest_first(
            fields in prop::collection::vec("[a-c]{0,2}", 1..5),
        ) {
            // Arrange
            let track_namespace = TrackNamespace::from(fields.as_slice());

            // Act
            let found: Vec<TrackNamespace> = namespace_and_prefixes(&track_namespace).collect();

            // Assert
            let model: Vec<TrackNamespace> = (1..=fields.len())
                .rev()
                .map(|count| TrackNamespace::from(&fields[..count]))
                .collect();
            prop_assert_eq!(found, model);
        }
    }

    #[test]
    fn prefixes_overlap_when_either_leads_the_other() {
        // Act / Assert
        assert!(namespace_prefixes_overlap(
            &ns("APP/site1"),
            &ns("APP/site1/cam1")
        ));
        assert!(namespace_prefixes_overlap(
            &ns("APP/site1/cam1"),
            &ns("APP/site1")
        ));
        assert!(!namespace_prefixes_overlap(
            &ns("APP/site1"),
            &ns("APP/site10")
        ));
    }

    #[test]
    fn a_track_key_prints_in_the_draft_18_form() {
        // Arrange
        let key = TrackKey::new(["example.net", "team2"], "report");

        // Act / Assert
        assert_eq!(key.to_string(), "example.2enet-team2--report");
    }
}
