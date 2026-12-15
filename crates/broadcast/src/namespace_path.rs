//! The text form `CatalogReader::open`, `BroadcastReader::run` and the
//! catalog's `namespace` take a Track Namespace in: its fields joined with
//! `/`, with `%` written as `%25` and `/` as `%2F` inside a field.

use moqt::TrackNamespace;

/// `fields` in the text form.
pub fn join_namespace(fields: &[impl AsRef<str>]) -> String {
    fields
        .iter()
        .map(|field| field.as_ref().replace('%', "%25").replace('/', "%2F"))
        .collect::<Vec<_>>()
        .join("/")
}

/// The namespace `path` names in the text form, the inverse of
/// `join_namespace`. The empty string is the namespace of no fields; a `%`
/// not starting `%25` or `%2F` stays literal.
pub fn parse_namespace_path(path: &str) -> TrackNamespace {
    if path.is_empty() {
        return TrackNamespace::default();
    }
    TrackNamespace::from_fields(
        path.split('/')
            .map(|field| field.replace("%2F", "/").replace("%25", "%")),
    )
}

#[cfg(test)]
mod tests {
    use proptest::{collection::vec, prelude::*};

    use super::*;

    #[test]
    fn the_empty_path_has_no_fields() {
        // Act / Assert
        assert_eq!(parse_namespace_path(""), TrackNamespace::default());
    }

    #[test]
    fn a_stray_percent_stays_literal() {
        // Act / Assert
        assert_eq!(
            parse_namespace_path("anon/100%/%2"),
            TrackNamespace::from(["anon", "100%", "%2"])
        );
    }

    proptest! {
        #[test]
        fn parsing_a_joined_path_gives_back_its_fields(
            fields in vec("[a-z%/]{1,4}", 1..4)
        ) {
            // Act
            let parsed = parse_namespace_path(&join_namespace(&fields));

            // Assert
            prop_assert_eq!(parsed, TrackNamespace::from(fields));
        }
    }
}
