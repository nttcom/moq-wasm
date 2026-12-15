//! Draft-14 (§1.4.3, §2.4.1) and draft-18 (§1.4.4, §2.4.1) length and field-count limits.

use std::ops::RangeInclusive;

use bytes::{Buf, Bytes};
use thiserror::Error;

use crate::modules::moqt::names::{TrackName, TrackNamespace};

pub(crate) const MAX_REASON_PHRASE_LENGTH: u64 = 1024;
/// Lengths are compared as `u64` before the cast, since `as usize` keeps
/// only the low 32 bits on wasm32.
const MAX_FULL_TRACK_NAME_LENGTH: u64 = 4096;
pub(crate) const MAX_TRACK_NAMESPACE_FIELDS: u64 = 32;

const FIELD_COUNT_OUT_OF_RANGE: &str = "track namespace field count out of range";
const NAMESPACE_TOO_LONG: &str = "track namespace longer than 4096 bytes";
const FULL_TRACK_NAME_TOO_LONG: &str = "full track name longer than 4096 bytes";

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub(crate) enum NameError {
    #[error("need more data to decode")]
    NeedMoreData,
    #[error("{0}")]
    ProtocolViolation(&'static str),
}

type GetInt<B> = fn(&mut B) -> Option<u64>;

fn get_int<B: Buf>(buf: &mut B, get: GetInt<B>) -> Result<u64, NameError> {
    get(buf).ok_or(NameError::NeedMoreData)
}

fn take(buf: &mut impl Buf, len: usize) -> Result<Bytes, NameError> {
    if buf.remaining() < len {
        return Err(NameError::NeedMoreData);
    }
    Ok(buf.copy_to_bytes(len))
}

pub(crate) fn get_reason_phrase<B: Buf>(buf: &mut B, get: GetInt<B>) -> Result<String, NameError> {
    let len = get_int(buf, get)?;
    if len > MAX_REASON_PHRASE_LENGTH {
        return Err(NameError::ProtocolViolation(
            "reason phrase longer than 1024 bytes",
        ));
    }
    Ok(String::from_utf8_lossy(&take(buf, len as usize)?).into_owned())
}

pub(crate) fn truncate_reason_phrase(reason: &str) -> &str {
    let mut len = reason.len().min(MAX_REASON_PHRASE_LENGTH as usize);
    while !reason.is_char_boundary(len) {
        len -= 1;
    }
    &reason[..len]
}

pub(crate) fn get_track_namespace<B: Buf>(
    buf: &mut B,
    get: GetInt<B>,
    fields: RangeInclusive<u64>,
) -> Result<TrackNamespace, NameError> {
    let count = get_int(buf, get)?;
    if !fields.contains(&count) {
        return Err(NameError::ProtocolViolation(FIELD_COUNT_OUT_OF_RANGE));
    }
    let mut namespace = Vec::with_capacity(count as usize);
    let mut total = 0u64;
    for _ in 0..count {
        let len = get_int(buf, get)?;
        total = total.saturating_add(len);
        if total > MAX_FULL_TRACK_NAME_LENGTH {
            return Err(NameError::ProtocolViolation(NAMESPACE_TOO_LONG));
        }
        namespace.push(take(buf, len as usize)?);
    }
    Ok(TrackNamespace::from_bytes(namespace))
}

pub(crate) fn get_track_name<B: Buf>(
    buf: &mut B,
    get: GetInt<B>,
    namespace: &TrackNamespace,
) -> Result<TrackName, NameError> {
    let len = get_int(buf, get)?;
    if byte_length(namespace).saturating_add(len) > MAX_FULL_TRACK_NAME_LENGTH {
        return Err(NameError::ProtocolViolation(FULL_TRACK_NAME_TOO_LONG));
    }
    Ok(TrackName::from(take(buf, len as usize)?))
}

pub(crate) fn check_track_namespace(
    namespace: &TrackNamespace,
    fields: RangeInclusive<u64>,
) -> Result<(), NameError> {
    if !fields.contains(&(namespace.fields().len() as u64)) {
        return Err(NameError::ProtocolViolation(FIELD_COUNT_OUT_OF_RANGE));
    }
    if byte_length(namespace) > MAX_FULL_TRACK_NAME_LENGTH {
        return Err(NameError::ProtocolViolation(NAMESPACE_TOO_LONG));
    }
    Ok(())
}

pub(crate) fn check_track_name(
    namespace: &TrackNamespace,
    name: &TrackName,
) -> Result<(), NameError> {
    if byte_length(namespace).saturating_add(name.as_bytes().len() as u64)
        > MAX_FULL_TRACK_NAME_LENGTH
    {
        return Err(NameError::ProtocolViolation(FULL_TRACK_NAME_TOO_LONG));
    }
    Ok(())
}

fn byte_length(namespace: &TrackNamespace) -> u64 {
    namespace
        .fields()
        .iter()
        .map(|field| field.len() as u64)
        .sum()
}

#[cfg(test)]
mod tests {
    use bytes::{Buf, BufMut, BytesMut};

    use super::{
        NameError, check_track_name, check_track_namespace, get_track_name, get_track_namespace,
    };
    use crate::modules::extensions::{buf_get_ext::BufGetExt, buf_put_ext::BufPutExt};
    use crate::modules::moqt::names::{TrackName, TrackNamespace};

    fn get_varint(buf: &mut impl Buf) -> Option<u64> {
        buf.try_get_varint().ok()
    }

    fn namespace_of(count: usize, total: usize) -> TrackNamespace {
        TrackNamespace::from_fields((0..count).map(|index| {
            let share = total / count;
            let len = if index == 0 {
                total - share * (count - 1)
            } else {
                share
            };
            "n".repeat(len)
        }))
    }

    #[test]
    fn a_namespace_of_32_fields_passes_and_33_fails() {
        // Act / Assert
        assert_eq!(check_track_namespace(&namespace_of(32, 32), 1..=32), Ok(()));
        assert!(check_track_namespace(&namespace_of(33, 33), 1..=32).is_err());
    }

    #[test]
    fn a_namespace_of_4096_bytes_passes_and_4097_fails() {
        // Act / Assert
        assert_eq!(
            check_track_namespace(&namespace_of(2, 4096), 1..=32),
            Ok(())
        );
        assert!(check_track_namespace(&namespace_of(2, 4097), 1..=32).is_err());
    }

    #[test]
    fn a_full_track_name_of_4096_bytes_passes_and_4097_fails() {
        // Arrange
        let namespace = namespace_of(2, 4000);

        // Act / Assert
        assert_eq!(
            check_track_name(&namespace, &TrackName::from("t".repeat(96))),
            Ok(())
        );
        assert!(check_track_name(&namespace, &TrackName::from("t".repeat(97))).is_err());
    }

    #[test]
    fn a_namespace_field_and_a_track_name_outside_utf8_are_read_as_their_bytes() {
        // Arrange
        let mut buf = BytesMut::new();
        buf.put_varint(2).unwrap();
        buf.put_length_prefixed(b"\xff").unwrap();
        buf.put_length_prefixed(b"\xc3\x28").unwrap();
        buf.put_length_prefixed(b"\x80").unwrap();
        let mut buf = buf.freeze();

        // Act
        let namespace = get_track_namespace(&mut buf, get_varint, 1..=32).unwrap();
        let name = get_track_name(&mut buf, get_varint, &namespace).unwrap();

        // Assert
        assert_eq!(
            namespace,
            TrackNamespace::from_fields([&b"\xff"[..], b"\xc3\x28"])
        );
        assert_eq!(name.as_bytes(), b"\x80");
    }

    const LENGTH_OVER_U32: u64 = (1 << 32) + 1;

    #[test]
    fn a_namespace_field_length_over_u32_is_a_protocol_violation() {
        // Arrange
        let mut buf = BytesMut::new();
        buf.put_varint(1).unwrap();
        buf.put_varint(LENGTH_OVER_U32).unwrap();
        buf.put_u8(b'n');

        // Act
        let result = get_track_namespace(&mut buf.freeze(), get_varint, 1..=32);

        // Assert
        assert!(
            matches!(result, Err(NameError::ProtocolViolation(_))),
            "{result:?}"
        );
    }

    #[test]
    fn a_track_name_length_over_u32_is_a_protocol_violation() {
        // Arrange
        let mut buf = BytesMut::new();
        buf.put_varint(LENGTH_OVER_U32).unwrap();
        buf.put_u8(b't');

        // Act
        let result = get_track_name(
            &mut buf.freeze(),
            get_varint,
            &TrackNamespace::from_fields(["n"]),
        );

        // Assert
        assert!(
            matches!(result, Err(NameError::ProtocolViolation(_))),
            "{result:?}"
        );
    }

    mod properties {
        use std::ops::RangeInclusive;

        use bytes::BytesMut;
        use proptest::prelude::*;

        use super::super::{
            MAX_REASON_PHRASE_LENGTH, check_track_name, check_track_namespace, get_track_name,
            get_track_namespace, truncate_reason_phrase,
        };
        use super::{get_varint, namespace_of};
        use crate::modules::extensions::buf_put_ext::BufPutExt;
        use crate::modules::moqt::names::{TrackName, TrackNamespace};
        use crate::modules::test_support::control_message_strategies::reason_phrase;

        fn byte_count() -> impl Strategy<Value = usize> {
            prop_oneof![4090..=4100usize, 0..=4200usize]
        }

        fn namespace() -> impl Strategy<Value = TrackNamespace> {
            (0..=34usize, byte_count()).prop_map(|(count, total)| namespace_of(count, total))
        }

        fn fields() -> impl Strategy<Value = RangeInclusive<u64>> {
            prop_oneof![Just(1..=32), Just(0..=32)]
        }

        fn written_namespace(namespace: &TrackNamespace) -> BytesMut {
            let mut buf = BytesMut::new();
            buf.put_varint(namespace.fields().len() as u64).unwrap();
            for field in namespace.fields() {
                buf.put_length_prefixed(field).unwrap();
            }
            buf
        }

        proptest! {
            #[test]
            fn a_namespace_passes_its_check_exactly_when_its_reader_accepts_it(
                namespace in namespace(),
                fields in fields(),
            ) {
                // Arrange
                let mut buf = written_namespace(&namespace).freeze();

                // Act
                let checked = check_track_namespace(&namespace, fields.clone());
                let read = get_track_namespace(&mut buf, get_varint, fields);

                // Assert
                prop_assert_eq!(checked.is_ok(), read.is_ok(), "{:?} / {:?}", checked, read);
            }

            #[test]
            fn a_full_track_name_passes_its_check_exactly_when_its_reader_accepts_it(
                namespace in namespace(),
                name_length in byte_count(),
            ) {
                // Arrange
                let name = TrackName::from("t".repeat(name_length));
                let mut buf = BytesMut::new();
                buf.put_length_prefixed(name.as_bytes()).unwrap();

                // Act
                let checked = check_track_name(&namespace, &name);
                let read = get_track_name(&mut buf.freeze(), get_varint, &namespace);

                // Assert
                prop_assert_eq!(checked.is_ok(), read.is_ok(), "{:?} / {:?}", checked, read);
            }

            #[test]
            fn a_reason_phrase_is_cut_to_its_longest_prefix_within_1024_bytes(
                reason in reason_phrase(),
            ) {
                // Act
                let cut = truncate_reason_phrase(&reason);

                // Assert
                let limit = MAX_REASON_PHRASE_LENGTH as usize;
                prop_assert!(reason.starts_with(cut));
                prop_assert!(cut.len() <= limit);
                let next = reason[cut.len()..].chars().next();
                prop_assert!(next.is_none_or(|next| cut.len() + next.len_utf8() > limit));
            }
        }
    }
}
