use anyhow::Context;
use bytes::BytesMut;

use crate::modules::{
    extensions::{buf_get_ext::BufGetExt, buf_put_ext::BufPutExt, wire_enum::wire_enum},
    moqt::control_plane::control_messages::messages::parameters::location::Location,
};

wire_enum! {
    #[derive(Debug, Clone)]
    enum FilterTypeValue: u64 {
        LatestGroup = 0x01,
        LatestObject = 0x02,
        AbsoluteStart = 0x03,
        AbsoluteRange = 0x04,
    }
}

#[derive(Debug, Clone, PartialEq, Copy)]
pub enum FilterType {
    LargestObject,
    NextGroupStart,
    AbsoluteStart {
        location: Location,
    },
    AbsoluteRange {
        location: Location,
        /// The last group included (draft-14 §9.7).
        end_group: u64,
    },
}

impl FilterType {
    /// draft-14 §9.7: the Start Location of a subscription with this filter,
    /// given the Largest Location of its SUBSCRIBE_OK (`None` when no content
    /// has been delivered yet). Returns `None`, and the subscription delivers
    /// nothing, when no Location follows the one the filter starts after;
    /// only draft-18 IDs reach `u64::MAX`.
    pub fn start_location(&self, largest: Option<Location>) -> Option<Location> {
        match (self, largest) {
            (Self::AbsoluteStart { location } | Self::AbsoluteRange { location, .. }, _) => {
                Some(*location)
            }
            (Self::LargestObject, Some(largest)) => largest.next(),
            (Self::NextGroupStart, Some(largest)) => Location {
                group_id: largest.group_id,
                object_id: u64::MAX,
            }
            .next(),
            (Self::LargestObject | Self::NextGroupStart, None) => Some(Location {
                group_id: 0,
                object_id: 0,
            }),
        }
    }

    /// The absolute filter from `location`; an `end_group_plus_one` of 0 means
    /// open-ended.
    pub(crate) fn absolute(location: Location, end_group_plus_one: u64) -> Self {
        match end_group_plus_one.checked_sub(1) {
            Some(end_group) => Self::AbsoluteRange {
                location,
                end_group,
            },
            None => Self::AbsoluteStart { location },
        }
    }

    /// The last group plus 1; 0 means open-ended.
    pub(crate) fn end_group_plus_one(&self) -> u64 {
        match self {
            Self::AbsoluteRange { end_group, .. } => end_group.checked_add(1).unwrap_or(0),
            Self::LargestObject | Self::NextGroupStart | Self::AbsoluteStart { .. } => 0,
        }
    }

    pub fn decode(bytes: &mut std::io::Cursor<&[u8]>) -> anyhow::Result<Self> {
        let filter_type_value = bytes.try_get_varint().context("filter type")?;
        let value = FilterTypeValue::try_from(filter_type_value).context("filter type value")?;
        match value {
            FilterTypeValue::LatestObject => Ok(FilterType::LargestObject),
            FilterTypeValue::LatestGroup => Ok(FilterType::NextGroupStart),
            FilterTypeValue::AbsoluteStart => {
                let start_location = Location::decode(bytes)?;
                Ok(FilterType::AbsoluteStart {
                    location: start_location,
                })
            }
            FilterTypeValue::AbsoluteRange => {
                let start_location = Location::decode(bytes)?;
                let end_group = bytes.try_get_varint().context("end group")?;
                Ok(FilterType::AbsoluteRange {
                    location: start_location,
                    end_group,
                })
            }
        }
    }

    pub fn encode(&self) -> anyhow::Result<BytesMut> {
        let mut payload = BytesMut::new();
        match self {
            FilterType::LargestObject => {
                payload.put_varint(FilterTypeValue::LatestObject.into())?;
                Ok(payload)
            }
            FilterType::NextGroupStart => {
                payload.put_varint(FilterTypeValue::LatestGroup.into())?;
                Ok(payload)
            }
            FilterType::AbsoluteStart { location } => {
                payload.put_varint(FilterTypeValue::AbsoluteStart.into())?;
                let bytes = location.encode()?;
                payload.unsplit(bytes);
                Ok(payload)
            }
            FilterType::AbsoluteRange {
                location,
                end_group,
            } => {
                payload.put_varint(FilterTypeValue::AbsoluteRange.into())?;
                let bytes = location.encode()?;
                payload.unsplit(bytes);
                payload.put_varint(*end_group)?;
                Ok(payload)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::FilterType;
    use crate::modules::moqt::control_plane::control_messages::messages::parameters::location::Location;
    use crate::modules::test_support::location;

    fn decode(payload: &[u8]) -> Option<FilterType> {
        FilterType::decode(&mut std::io::Cursor::new(payload)).ok()
    }

    #[test]
    fn defined_filter_types_round_trip() {
        // Arrange
        let filter_types = [
            FilterType::LargestObject,
            FilterType::NextGroupStart,
            FilterType::AbsoluteStart {
                location: location(2, 7),
            },
            FilterType::AbsoluteRange {
                location: location(2, 7),
                end_group: 300,
            },
        ];

        for filter_type in filter_types {
            // Act
            let decoded = decode(&filter_type.encode().unwrap());

            // Assert
            assert_eq!(decoded, Some(filter_type));
        }
    }

    #[test]
    fn payload_truncated_before_filter_type_is_rejected() {
        // Act / Assert
        assert_eq!(decode(&[]), None);
    }

    #[test]
    fn unknown_multi_byte_filter_type_is_rejected() {
        // Arrange: 0x40 0xFA is the two-byte varint 250
        let payload = [0x40, 0xFA];

        // Act / Assert
        assert_eq!(decode(&payload), None);
    }

    #[test]
    fn largest_object_starts_after_the_largest_location() {
        // Act
        let start = FilterType::LargestObject.start_location(Some(location(5, 3)));

        // Assert
        assert_eq!(start, Some(location(5, 4)));
    }

    #[test]
    fn next_group_start_starts_at_the_next_group() {
        // Act
        let start = FilterType::NextGroupStart.start_location(Some(location(5, 3)));

        // Assert
        assert_eq!(start, Some(location(6, 0)));
    }

    #[test]
    fn filter_without_delivered_content_starts_at_the_beginning() {
        // Act
        let start = FilterType::NextGroupStart.start_location(None);

        // Assert
        assert_eq!(start, Some(location(0, 0)));
    }

    #[test]
    fn absolute_start_keeps_the_requested_location_below_the_largest() {
        // Arrange
        let filter_type = FilterType::AbsoluteStart {
            location: location(2, 0),
        };

        // Act
        let start = filter_type.start_location(Some(location(5, 3)));

        // Assert
        assert_eq!(start, Some(location(2, 0)));
    }

    #[test]
    fn largest_object_after_the_largest_object_id_starts_at_the_next_group() {
        // Act
        let start = FilterType::LargestObject.start_location(Some(location(5, u64::MAX)));

        // Assert
        assert_eq!(start, Some(location(6, 0)));
    }

    #[test]
    fn largest_object_after_the_last_location_has_no_start() {
        // Act
        let start = FilterType::LargestObject.start_location(Some(Location::MAX));

        // Assert
        assert_eq!(start, None);
    }

    #[test]
    fn next_group_start_in_the_largest_group_has_no_start() {
        // Act
        let start = FilterType::NextGroupStart.start_location(Some(location(u64::MAX, 3)));

        // Assert
        assert_eq!(start, None);
    }
}
