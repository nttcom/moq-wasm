use std::time::Duration;

use crate::modules::executor::now;

pub(crate) mod connection;
pub(crate) mod endpoint;
pub(crate) mod fetch_handle;
pub(crate) mod fetch_range;
pub(crate) mod group_cutover;
pub(crate) mod handshake;
pub(crate) mod namespace_watchers;
pub(crate) mod original_publisher;
pub(crate) mod pending_publish_namespace;
pub(crate) mod publisher;
pub(crate) mod request_failure;
#[cfg(all(not(target_arch = "wasm32"), any(test, feature = "self-signed-cert")))]
pub(crate) mod self_signed_cert;
pub(crate) mod send_targets;
pub(crate) mod session;
pub(crate) mod session_context;
pub(crate) mod session_creator;
pub(crate) mod session_events;
pub(crate) mod subscriber;
pub(crate) mod subscription;
pub(crate) mod token_keeper;
pub(crate) mod track_reader;
pub(crate) mod track_writer;

/// Joins Track Namespace fields with `/`, escaping `%` as `%25` and `/` as
/// `%2F` in each field so [`namespace_tuple`] splits the result back into the
/// same fields.
pub fn join_namespace(fields: &[impl AsRef<str>]) -> String {
    fields
        .iter()
        .map(|field| field.as_ref().replace('%', "%25").replace('/', "%2F"))
        .collect::<Vec<_>>()
        .join("/")
}

/// Splits a [`join_namespace`] result back into its Track Namespace fields.
/// The empty string is the tuple of no fields; a `%` not starting `%25` or
/// `%2F` stays literal.
pub fn namespace_tuple(namespace: &str) -> Vec<String> {
    if namespace.is_empty() {
        return Vec::new();
    }
    namespace
        .split('/')
        .map(|field| field.replace("%2F", "/").replace("%25", "%"))
        .collect()
}

/// Milliseconds from `since`, a reading of `executor::now`, to now.
pub(crate) fn elapsed_ms(since: Duration) -> u64 {
    now().saturating_sub(since).as_millis() as u64
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn the_empty_string_is_the_namespace_of_no_fields() {
        // Act / Assert
        assert!(namespace_tuple("").is_empty());
    }

    #[test]
    fn fields_without_a_slash_or_percent_join_unchanged() {
        // Act / Assert
        assert_eq!(
            join_namespace(&["anon", "room", "alice"]),
            "anon/room/alice"
        );
    }

    #[test]
    fn a_field_containing_a_slash_stays_one_field() {
        // Arrange
        let fields = ["anon", "directory/filename"];

        // Act
        let joined = join_namespace(&fields);

        // Assert
        assert_eq!(joined, "anon/directory%2Ffilename");
        assert_eq!(namespace_tuple(&joined), fields);
    }

    #[test]
    fn a_percent_not_starting_an_escape_stays_literal() {
        // Act / Assert
        assert_eq!(namespace_tuple("anon/100%/%2"), ["anon", "100%", "%2"]);
    }

    fn field() -> impl Strategy<Value = String> {
        prop_oneof![
            Just(String::new()),
            Just("/".to_string()),
            Just("%".to_string()),
            Just("%2F".to_string()),
            Just("%25".to_string()),
            "[a/%2F5]{1,8}",
        ]
    }

    /// The single empty field joins to `""`, which is the tuple of no fields;
    /// draft-18 §2.4.1 forbids empty fields, so the codec never yields it.
    fn tuple() -> impl Strategy<Value = Vec<String>> {
        prop::collection::vec(field(), 0..6).prop_filter("[\"\"] joins as []", |fields| {
            fields.as_slice() != [String::new()]
        })
    }

    proptest! {
        #[test]
        fn namespace_tuple_splits_join_namespace_back_into_its_fields(fields in tuple()) {
            // Act
            let split = namespace_tuple(&join_namespace(&fields));

            // Assert
            prop_assert_eq!(split, fields);
        }
    }
}
