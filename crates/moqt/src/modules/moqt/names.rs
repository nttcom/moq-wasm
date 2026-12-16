//! Track Namespace and Track Name (draft-14 §2.4.1, draft-18 §2.4.1): byte
//! sequences that peers compare exactly, whatever their encoding.
//!
//! Both print in the form draft-18 §1.5 recommends for logs and keys: each
//! byte outside `[A-Za-z0-9_]` becomes `.` and two lowercase hex digits,
//! and namespace fields are joined by `-`.

use std::fmt::{self, Write};
use std::str::FromStr;

use bytes::Bytes;
use thiserror::Error;

/// An ordered tuple of Track Namespace fields, compared and hashed by their
/// bytes. `Display` prints the draft-18 §1.5 form (`example.2enet-team2`),
/// which `FromStr` reads back. The tuple of no fields and the tuple of one
/// empty field both print as the empty string, which reads back as the
/// tuple of no fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TrackNamespace(Vec<Bytes>);

impl TrackNamespace {
    /// Takes each field's bytes as they are.
    pub fn from_fields<F: AsRef<[u8]>>(fields: impl IntoIterator<Item = F>) -> Self {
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

    pub fn fields(&self) -> &[Bytes] {
        &self.0
    }

    /// Field-wise: `(a, b)` leads `(a, b)` and `(a, b, c)`, not `(a, bc)`;
    /// the tuple of no fields leads every namespace.
    pub fn starts_with(&self, prefix: &TrackNamespace) -> bool {
        self.0.starts_with(&prefix.0)
    }

    /// `self` and each of its leading-field prefixes, longest first, down to
    /// the tuple of one field: the namespaces whose publisher serves a track
    /// in `self` (Namespace Prefix Matching, draft-18 §9.5, draft-14 §8.4).
    pub fn prefixes(&self) -> impl Iterator<Item = TrackNamespace> + '_ {
        (1..=self.0.len())
            .rev()
            .map(|len| Self(self.0[..len].to_vec()))
    }

    /// The fields as text; `None` when a field is not UTF-8.
    pub fn utf8_fields(&self) -> Option<Vec<&str>> {
        self.0
            .iter()
            .map(|field| std::str::from_utf8(field).ok())
            .collect()
    }

    /// The fields from index `start` on; panics past the last field, as
    /// slice indexing does.
    pub(crate) fn fields_from(&self, start: usize) -> TrackNamespace {
        Self(self.0[start..].to_vec())
    }

    /// `self` followed by the fields of `suffix`.
    pub(crate) fn concat(&self, suffix: &TrackNamespace) -> TrackNamespace {
        Self([self.0.as_slice(), suffix.0.as_slice()].concat())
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
        for (index, field) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_char('-')?;
            }
            render(field, f)?;
        }
        Ok(())
    }
}

impl FromStr for TrackNamespace {
    type Err = ParseNameError;

    /// Reads the draft-18 §1.5 form, refusing what §1.5.1 calls invalid: an
    /// uppercase or missing hex digit, a byte hex-encoded that has a literal
    /// form, or a character outside `[A-Za-z0-9_.-]`.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.is_empty() {
            return Ok(Self::default());
        }
        text.split('-')
            .map(parse)
            .collect::<Result<_, _>>()
            .map(Self)
    }
}

/// A Track Name, compared and hashed by its bytes. `Display` prints the
/// draft-18 §1.5 form; the `From` conversions take the bytes as they are.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TrackName(Bytes);

pub(crate) type FullTrackName = (TrackNamespace, TrackName);

impl TrackName {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The name as text; `None` when it is not UTF-8.
    pub fn to_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok()
    }
}

impl AsRef<[u8]> for TrackName {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl From<Bytes> for TrackName {
    fn from(name: Bytes) -> Self {
        Self(name)
    }
}

impl From<&[u8]> for TrackName {
    fn from(name: &[u8]) -> Self {
        Self(Bytes::copy_from_slice(name))
    }
}

impl From<Vec<u8>> for TrackName {
    fn from(name: Vec<u8>) -> Self {
        Self(Bytes::from(name))
    }
}

impl From<&str> for TrackName {
    fn from(name: &str) -> Self {
        Self(Bytes::copy_from_slice(name.as_bytes()))
    }
}

impl From<&String> for TrackName {
    fn from(name: &String) -> Self {
        Self::from(name.as_str())
    }
}

impl From<String> for TrackName {
    fn from(name: String) -> Self {
        Self(Bytes::from(name))
    }
}

/// Byte comparison, as a catalog entry is matched (MSF draft-02 §11.2.3).
impl PartialEq<str> for TrackName {
    fn eq(&self, other: &str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<&str> for TrackName {
    fn eq(&self, other: &&str) -> bool {
        self == *other
    }
}

impl fmt::Display for TrackName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        render(&self.0, f)
    }
}

/// Text that is not in the draft-18 §1.5 form.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("not a draft-18 §1.5 serialized name: {0}")]
pub struct ParseNameError(&'static str);

/// The bytes §1.5 prints as they are.
fn literal(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn render(bytes: &[u8], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    for &byte in bytes {
        if literal(byte) {
            f.write_char(char::from(byte))?;
        } else {
            write!(f, ".{byte:02x}")?;
        }
    }
    Ok(())
}

fn parse(text: &str) -> Result<Bytes, ParseNameError> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        if literal(byte) {
            bytes.push(byte);
            rest = tail;
            continue;
        }
        if byte != b'.' {
            return Err(ParseNameError("a character outside [A-Za-z0-9_.-]"));
        }
        let [high, low, tail @ ..] = tail else {
            return Err(ParseNameError("a period not followed by two hex digits"));
        };
        let value = hex_digit(*high)? << 4 | hex_digit(*low)?;
        if literal(value) {
            return Err(ParseNameError("a hex-encoded byte that has a literal form"));
        }
        bytes.push(value);
        rest = tail;
    }
    Ok(Bytes::from(bytes))
}

/// The value of a lowercase hex digit (§1.5.1).
fn hex_digit(digit: u8) -> Result<u8, ParseNameError> {
    match digit {
        b'0'..=b'9' => Ok(digit - b'0'),
        b'a'..=b'f' => Ok(digit - b'a' + 10),
        _ => Err(ParseNameError(
            "a period not followed by two lowercase hex digits",
        )),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::{TrackName, TrackNamespace};

    #[test]
    fn the_draft_18_example_prints_and_parses_back() {
        // Arrange
        let namespace = TrackNamespace::from(["example.net", "team2", "project_x"]);

        // Act
        let rendered = namespace.to_string();

        // Assert
        assert_eq!(rendered, "example.2enet-team2-project_x");
        assert_eq!(rendered.parse::<TrackNamespace>(), Ok(namespace));
        assert_eq!(TrackName::from("report").to_string(), "report");
    }

    #[test]
    fn bytes_outside_the_literal_set_print_as_lowercase_hex() {
        // Act / Assert
        assert_eq!(TrackName::from(&b"a-b/\xff"[..]).to_string(), "a.2db.2f.ff");
        assert_eq!(TrackNamespace::from(["", "a"]).to_string(), "-a");
    }

    #[test]
    fn the_empty_string_is_the_namespace_of_no_fields() {
        // Act / Assert
        assert_eq!("".parse::<TrackNamespace>(), Ok(TrackNamespace::default()));
        assert_eq!(TrackNamespace::default().to_string(), "");
    }

    #[test]
    fn text_section_1_5_1_calls_invalid_is_refused() {
        // Act / Assert
        for invalid in ["a.2D", "a.61", "a.", "a.2", "a b", "a/b", "a%2Fb"] {
            assert!(invalid.parse::<TrackNamespace>().is_err(), "{invalid}");
        }
    }

    #[test]
    fn prefixes_are_the_leading_fields_longest_first() {
        // Arrange
        let namespace = TrackNamespace::from(["a", "b", "c"]);

        // Act
        let prefixes: Vec<_> = namespace.prefixes().collect();

        // Assert
        assert_eq!(
            prefixes,
            [
                TrackNamespace::from(["a", "b", "c"]),
                TrackNamespace::from(["a", "b"]),
                TrackNamespace::from(["a"]),
            ]
        );
    }

    #[test]
    fn a_namespace_with_a_field_that_is_not_utf8_has_no_utf8_fields() {
        // Act / Assert
        assert_eq!(
            TrackNamespace::from(["a", "b"]).utf8_fields(),
            Some(vec!["a", "b"])
        );
        assert_eq!(
            TrackNamespace::from_fields([&b"a"[..], &b"\xff"[..]]).utf8_fields(),
            None
        );
    }

    /// Bytes weighted to the ones §1.5 treats apart: the separator `-`, the
    /// escape `.`, `_`, the edges of the literal ranges and non-UTF-8 bytes.
    fn field() -> impl Strategy<Value = Vec<u8>> {
        let byte = prop_oneof![
            prop::sample::select(&b"-._/%09azAZ\x00\x7f\x80\xff"[..]),
            any::<u8>(),
        ];
        prop::collection::vec(byte, 0..8)
    }

    /// The tuple of one empty field prints as the tuple of no fields.
    fn namespace() -> impl Strategy<Value = TrackNamespace> {
        prop::collection::vec(field(), 0..5)
            .prop_filter("[\"\"] prints as []", |fields| {
                fields.as_slice() != [Vec::<u8>::new()]
            })
            .prop_map(TrackNamespace::from)
    }

    proptest! {
        #[test]
        fn a_printed_namespace_parses_back_into_its_fields(namespace in namespace()) {
            // Act
            let parsed = namespace.to_string().parse::<TrackNamespace>();

            // Assert
            prop_assert_eq!(parsed, Ok(namespace));
        }

        #[test]
        fn a_printed_name_uses_only_url_and_filename_safe_characters(name in field()) {
            // Act
            let rendered = TrackName::from(name).to_string();

            // Assert
            prop_assert!(
                rendered.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_.".contains(&byte)),
                "{}",
                rendered
            );
        }

        #[test]
        fn starts_with_matches_a_slice_prefix_model(
            namespace in prop::collection::vec(field(), 0..5),
            prefix in prop::collection::vec(field(), 0..5),
            shared in 0..5usize,
        ) {
            // Arrange: often a real prefix of the namespace
            let prefix = if shared <= namespace.len() && shared % 2 == 0 {
                namespace[..shared].to_vec()
            } else {
                prefix
            };

            // Act
            let starts = TrackNamespace::from(namespace.clone())
                .starts_with(&TrackNamespace::from(prefix.clone()));

            // Assert
            prop_assert_eq!(starts, namespace.starts_with(&prefix));
        }
    }
}
