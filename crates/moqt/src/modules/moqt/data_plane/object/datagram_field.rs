use anyhow::Context;
use bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::modules::{
    extensions::{buf_get_ext::BufGetExt, buf_put_ext::BufPutExt},
    moqt::data_plane::object::{extension_headers::ExtensionHeaders, object_status::ObjectStatus},
};

const EXTENSIONS_PRESENT: u64 = 0x01;
const END_OF_GROUP: u64 = 0x02;
const OBJECT_ID_ABSENT: u64 = 0x04;
const STATUS: u64 = 0x20;

// draft-14 §10.3.1 Table 6: status types never omit the Object ID and never end the group.
fn is_defined_type(message_type: u64) -> bool {
    matches!(message_type, 0x00..=0x07 | 0x20 | 0x21)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObjectDatagramPayload {
    Payload(Bytes),
    Status(ObjectStatus),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatagramField {
    pub object_id: Option<u64>,
    pub publisher_priority: u8,
    pub extension_headers: Option<ExtensionHeaders>,
    pub end_of_group: bool,
    pub payload: ObjectDatagramPayload,
}

impl DatagramField {
    pub fn resolve_object_id(&self) -> u64 {
        self.object_id.unwrap_or(0)
    }

    pub(crate) fn decode(message_type: u64, data: &mut BytesMut) -> anyhow::Result<Self> {
        if !is_defined_type(message_type) {
            anyhow::bail!("undefined OBJECT_DATAGRAM type {message_type:#x}");
        }
        let has = |flag: u64| message_type & flag != 0;
        let end_of_group = has(END_OF_GROUP);
        let object_id = if has(OBJECT_ID_ABSENT) {
            None
        } else {
            Some(data.try_get_varint().context("object id")?)
        };
        let publisher_priority = data.try_get_u8().context("publisher priority")?;
        let extension_headers = if has(EXTENSIONS_PRESENT) {
            let extension_headers = ExtensionHeaders::decode(data).context("extension headers")?;
            if extension_headers.key_value_pairs.is_empty() {
                anyhow::bail!("extensions present datagram with an empty extension block");
            }
            Some(extension_headers)
        } else {
            None
        };
        let payload = if has(STATUS) {
            let status = data.try_get_u8().context("status")?;
            ObjectDatagramPayload::Status(ObjectStatus::try_from(status).context("object status")?)
        } else {
            ObjectDatagramPayload::Payload(data.split().freeze())
        };
        Ok(Self {
            object_id,
            publisher_priority,
            extension_headers,
            end_of_group,
            payload,
        })
    }

    pub(crate) fn encode(&self) -> anyhow::Result<(u64, BytesMut)> {
        let extension_headers = self
            .extension_headers
            .as_ref()
            .filter(|headers| !headers.key_value_pairs.is_empty());
        let message_type = (u64::from(extension_headers.is_some()) * EXTENSIONS_PRESENT)
            | (u64::from(self.end_of_group) * END_OF_GROUP)
            | (u64::from(self.object_id.is_none()) * OBJECT_ID_ABSENT)
            | (u64::from(matches!(self.payload, ObjectDatagramPayload::Status(_))) * STATUS);
        if !is_defined_type(message_type) {
            anyhow::bail!(
                "undefined OBJECT_DATAGRAM type {message_type:#x}: a status needs an Object ID and cannot end the group"
            );
        }
        let mut buf = BytesMut::new();
        if let Some(object_id) = self.object_id {
            buf.put_varint(object_id)?;
        }
        buf.put_u8(self.publisher_priority);
        if let Some(extension_headers) = extension_headers {
            buf.unsplit(extension_headers.encode()?);
        }
        match &self.payload {
            ObjectDatagramPayload::Payload(payload) => buf.extend_from_slice(payload),
            ObjectDatagramPayload::Status(status) => buf.put_u8(*status as u8),
        }
        Ok((message_type, buf))
    }
}

#[cfg(test)]
mod tests {
    use bytes::{Bytes, BytesMut};
    use proptest::{collection::vec, option, prelude::*, sample::select};

    use super::{DatagramField, ObjectDatagramPayload};
    use crate::modules::{
        moqt::data_plane::object::{
            extension_headers::ExtensionHeaders, object_status::ObjectStatus,
        },
        test_support::{
            control_message_strategies::varint, object_strategies::draft14_extension_headers,
        },
    };

    const PAYLOAD: &[u8] = &[0xAA, 0xBB];
    const ENCODED_STATUS: &[u8] = &[0x01];

    fn payload(object_id: Option<u64>) -> DatagramField {
        DatagramField {
            object_id,
            publisher_priority: 0x80,
            extension_headers: None,
            end_of_group: false,
            payload: ObjectDatagramPayload::Payload(Bytes::from_static(PAYLOAD)),
        }
    }

    fn status(object_id: Option<u64>) -> DatagramField {
        DatagramField {
            payload: ObjectDatagramPayload::Status(ObjectStatus::DoesNotExist),
            ..payload(object_id)
        }
    }

    fn with_extensions(field: DatagramField) -> DatagramField {
        let mut extension_headers = ExtensionHeaders::default();
        extension_headers.push_prior_group_id_gap(3);
        DatagramField {
            extension_headers: Some(extension_headers),
            ..field
        }
    }

    fn ending_group(field: DatagramField) -> DatagramField {
        DatagramField {
            end_of_group: true,
            ..field
        }
    }

    #[test]
    fn every_defined_type_round_trips_with_its_wire_bytes() {
        // Arrange
        let id: &[u8] = &[0x05];
        let priority: &[u8] = &[0x80];
        let ext: &[u8] = &[0x02, 0x3C, 0x03];
        let cases = [
            (payload(Some(5)), 0x00, [id, priority, PAYLOAD].concat()),
            (
                with_extensions(payload(Some(5))),
                0x01,
                [id, priority, ext, PAYLOAD].concat(),
            ),
            (
                ending_group(payload(Some(5))),
                0x02,
                [id, priority, PAYLOAD].concat(),
            ),
            (
                ending_group(with_extensions(payload(Some(5)))),
                0x03,
                [id, priority, ext, PAYLOAD].concat(),
            ),
            (payload(None), 0x04, [priority, PAYLOAD].concat()),
            (
                with_extensions(payload(None)),
                0x05,
                [priority, ext, PAYLOAD].concat(),
            ),
            (
                ending_group(payload(None)),
                0x06,
                [priority, PAYLOAD].concat(),
            ),
            (
                ending_group(with_extensions(payload(None))),
                0x07,
                [priority, ext, PAYLOAD].concat(),
            ),
            (
                status(Some(5)),
                0x20,
                [id, priority, ENCODED_STATUS].concat(),
            ),
            (
                with_extensions(status(Some(5))),
                0x21,
                [id, priority, ext, ENCODED_STATUS].concat(),
            ),
        ];
        for (field, expected_type, expected_bytes) in cases {
            // Act
            let (message_type, encoded) = field.encode().unwrap();
            let mut received = BytesMut::from(&expected_bytes[..]);
            let decoded = DatagramField::decode(expected_type, &mut received).unwrap();
            // Assert
            assert_eq!(message_type, expected_type);
            assert_eq!(encoded.to_vec(), expected_bytes, "type {expected_type:#x}");
            assert_eq!(decoded, field, "type {expected_type:#x}");
            assert!(received.is_empty(), "type {expected_type:#x}");
        }
    }

    fn fields() -> impl Strategy<Value = DatagramField> {
        let payload_field = (
            option::of(varint()),
            any::<bool>(),
            vec(any::<u8>(), 0..64)
                .prop_map(|payload| ObjectDatagramPayload::Payload(payload.into())),
        );
        // draft-14 §10.3.1 Table 6: a status has an Object ID and ends no group.
        let status_field = (
            varint().prop_map(Some),
            Just(false),
            select(vec![
                ObjectStatus::Normal,
                ObjectStatus::DoesNotExist,
                ObjectStatus::EndOfGroup,
                ObjectStatus::EndOfTrack,
            ])
            .prop_map(ObjectDatagramPayload::Status),
        );
        // An empty block is sent as no block.
        let extension_headers = draft14_extension_headers()
            .prop_map(|headers| (!headers.key_value_pairs.is_empty()).then_some(headers));
        (
            prop_oneof![payload_field, status_field],
            any::<u8>(),
            extension_headers,
        )
            .prop_map(
                |((object_id, end_of_group, payload), publisher_priority, extension_headers)| {
                    DatagramField {
                        object_id,
                        publisher_priority,
                        extension_headers,
                        end_of_group,
                        payload,
                    }
                },
            )
    }

    proptest! {
        #[test]
        fn any_defined_field_round_trips(field in fields()) {
            // Act
            let (message_type, mut encoded) = field.encode().unwrap();
            let decoded = DatagramField::decode(message_type, &mut encoded).unwrap();

            // Assert
            prop_assert_eq!(decoded, field);
            prop_assert!(encoded.is_empty());
        }
    }

    #[test]
    fn undefined_types_are_rejected_on_decode() {
        for message_type in [0x08, 0x22, 0x23, 0x24, 0x26, 0x40] {
            // Arrange
            let mut received = BytesMut::from(&[0x01, 0x05, 0x80, 0x01][..]);
            // Act / Assert
            assert!(
                DatagramField::decode(message_type, &mut received).is_err(),
                "type {message_type:#x}"
            );
        }
    }

    #[test]
    fn extensions_present_with_an_empty_block_is_rejected_on_decode() {
        // Arrange: Object ID 5, priority 0x80, extension length 0, payload
        let mut received = BytesMut::from(&[0x05, 0x80, 0x00, 0xAA][..]);
        // Act / Assert
        assert!(DatagramField::decode(0x01, &mut received).is_err());
    }

    #[test]
    fn empty_extension_headers_are_sent_without_the_extensions_present_flag() {
        // Arrange
        let field = DatagramField {
            extension_headers: Some(ExtensionHeaders::default()),
            ..payload(Some(5))
        };
        // Act
        let (message_type, encoded) = field.encode().unwrap();
        // Assert
        assert_eq!(message_type, 0x00);
        assert_eq!(encoded.to_vec(), [&[0x05, 0x80][..], PAYLOAD].concat());
    }

    #[test]
    fn status_that_ends_the_group_or_omits_the_object_id_is_rejected_on_encode() {
        // Arrange
        let fields = [ending_group(status(Some(5))), status(None)];
        for field in fields {
            // Act / Assert
            assert!(field.encode().is_err(), "{field:?}");
        }
    }

    #[test]
    fn present_object_id_is_returned_as_is() {
        // Arrange
        let field = payload(Some(7));
        // Act / Assert
        assert_eq!(field.resolve_object_id(), 7);
    }

    #[test]
    fn omitted_object_id_resolves_to_zero() {
        // Arrange
        let field = ending_group(payload(None));
        // Act / Assert
        assert_eq!(field.resolve_object_id(), 0);
    }
}
