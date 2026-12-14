//! Track Namespace and Track Name (draft-14 §2.4.1, draft-18 §2.4.1): byte
//! sequences that peers compare exactly, whatever their encoding.

use std::fmt;

use bytes::Bytes;

use crate::modules::moqt::domains::join_namespace;

/// An ordered tuple of Track Namespace fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub(crate) struct TrackNamespace(Vec<Bytes>);

impl TrackNamespace {
    pub(crate) fn from_fields<F: AsRef<[u8]>>(fields: impl IntoIterator<Item = F>) -> Self {
        Self(
            fields
                .into_iter()
                .map(|field| Bytes::copy_from_slice(field.as_ref()))
                .collect(),
        )
    }

    pub(crate) fn from_bytes(fields: Vec<Bytes>) -> Self {
        Self(fields)
    }

    pub(crate) fn fields(&self) -> &[Bytes] {
        &self.0
    }

    /// Field-wise: `(a, b)` leads `(a, b)` and `(a, b, c)`, not `(a, bc)`.
    pub(crate) fn starts_with(&self, prefix: &TrackNamespace) -> bool {
        self.0.starts_with(&prefix.0)
    }

    /// `self` followed by the fields of `suffix`.
    pub(crate) fn concat(&self, suffix: &TrackNamespace) -> TrackNamespace {
        Self([self.0.as_slice(), suffix.0.as_slice()].concat())
    }

    /// The fields from the `start`th on. Panics when `start` is past the
    /// last field, like slice indexing.
    pub(crate) fn fields_from(&self, start: usize) -> TrackNamespace {
        Self(self.0[start..].to_vec())
    }

    /// The fields as text, replacing bytes that are not UTF-8.
    pub(crate) fn to_strings(&self) -> Vec<String> {
        self.0
            .iter()
            .map(|field| String::from_utf8_lossy(field).into_owned())
            .collect()
    }
}

impl<F: AsRef<[u8]>> From<Vec<F>> for TrackNamespace {
    fn from(fields: Vec<F>) -> Self {
        Self::from_fields(fields)
    }
}

impl<F: AsRef<[u8]>> From<&[F]> for TrackNamespace {
    fn from(fields: &[F]) -> Self {
        Self::from_fields(fields)
    }
}

impl<F: AsRef<[u8]>, const N: usize> From<[F; N]> for TrackNamespace {
    fn from(fields: [F; N]) -> Self {
        Self::from_fields(fields)
    }
}

impl fmt::Display for TrackNamespace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&join_namespace(&self.to_strings()))
    }
}

/// The Track Name of a Full Track Name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub(crate) struct TrackName(Bytes);

impl TrackName {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The name as text, replacing bytes that are not UTF-8.
    pub(crate) fn to_string_lossy(&self) -> String {
        String::from_utf8_lossy(&self.0).into_owned()
    }
}

impl From<Bytes> for TrackName {
    fn from(name: Bytes) -> Self {
        Self(name)
    }
}

impl From<&str> for TrackName {
    fn from(name: &str) -> Self {
        Self(Bytes::copy_from_slice(name.as_bytes()))
    }
}

impl From<String> for TrackName {
    fn from(name: String) -> Self {
        Self(Bytes::from(name))
    }
}

impl fmt::Display for TrackName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&String::from_utf8_lossy(&self.0))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::TrackNamespace;

    /// Fields weighted to the empty field and to fields that lead one another.
    fn fields() -> impl Strategy<Value = Vec<Vec<u8>>> {
        let field = prop_oneof![
            Just(Vec::new()),
            Just(b"a".to_vec()),
            Just(b"ab".to_vec()),
            prop::collection::vec(any::<u8>(), 0..4),
        ];
        prop::collection::vec(field, 0..5)
    }

    proptest! {
        #[test]
        fn starts_with_matches_whole_leading_fields(
            namespace in fields(),
            other in fields(),
            shared in 0..6usize,
        ) {
            // Arrange: half the prefixes are leading fields of the namespace
            let prefix = if shared % 2 == 0 && shared / 2 <= namespace.len() {
                namespace[..shared / 2].to_vec()
            } else {
                other
            };

            // Act
            let starts = TrackNamespace::from(namespace.clone())
                .starts_with(&TrackNamespace::from(prefix.clone()));

            // Assert
            prop_assert_eq!(starts, namespace.starts_with(&prefix));
        }
    }
}
