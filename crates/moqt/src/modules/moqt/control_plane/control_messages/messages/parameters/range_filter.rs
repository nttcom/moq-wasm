//! Range Filters (draft-23 §3.3.2, §8.6, §9.19.10-§9.19.14).

use std::ops::RangeInclusive;

use bytes::{Buf, BufMut};
use thiserror::Error;

use crate::modules::{
    extensions::wire_enum::wire_enum,
    moqt::{
        control_plane::control_messages::{
            key_value_pair::{KeyValuePair, VariantType},
            messages::parameters::track_properties::{IMMUTABLE_PROPERTIES, TrackProperties},
        },
        data_plane::object::extension_headers::ExtensionHeaders,
        version::draft18::codec::{DecodeError, get_length_prefixed, get_u8, get_vi64, put_vi64},
    },
};

wire_enum! {
    /// The five Range Filter parameters, valued by their parameter type.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum FilterKind: u64 {
        SubgroupId = 0x25,
        ObjectId = 0x26,
        PublisherPriority = 0x27,
        ObjectProperty = 0x28,
        TrackProperty = 0x29,
    }
}

/// What a Range Filter compares with its ranges. The property variants hold
/// the Property Type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FilterTarget {
    SubgroupId,
    ObjectId,
    PublisherPriority,
    ObjectProperty(u64),
    TrackProperty(u64),
}

impl FilterTarget {
    pub fn kind(&self) -> FilterKind {
        match self {
            Self::SubgroupId => FilterKind::SubgroupId,
            Self::ObjectId => FilterKind::ObjectId,
            Self::PublisherPriority => FilterKind::PublisherPriority,
            Self::ObjectProperty(_) => FilterKind::ObjectProperty,
            Self::TrackProperty(_) => FilterKind::TrackProperty,
        }
    }

    fn property_type(&self) -> Option<u64> {
        match self {
            Self::ObjectProperty(property_type) | Self::TrackProperty(property_type) => {
                Some(*property_type)
            }
            Self::SubgroupId | Self::ObjectId | Self::PublisherPriority => None,
        }
    }
}

/// Why a filter is refused with INVALID_FILTER.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum RangeFilterError {
    #[error("a range filter needs at least one range")]
    NoRanges,
    #[error("a range ends before it starts")]
    InvertedRange,
    #[error("a range starts before the previous one ends")]
    UnorderedRanges,
    #[error("a publisher priority range goes above 255")]
    PriorityOutOfRange,
    #[error("property type {0:#x} is odd, so its value is not an integer")]
    OddPropertyType(u64),
    #[error("a range delta goes past 2^64-1")]
    DeltaOverflow,
    #[error("set {set_id} filters {target:?} twice")]
    Repeated { set_id: u8, target: FilterTarget },
}

/// One Range Filter parameter: a value passes when any of its ranges holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeFilter {
    set_id: u8,
    target: FilterTarget,
    ranges: Vec<RangeInclusive<u64>>,
}

impl RangeFilter {
    /// The ranges ascend, and each starts at or after the end of the one
    /// before, as the §8.6 deltas require. A range ending at `u64::MAX` in the
    /// last place is open-ended. A publisher priority range ends at 255 at most
    /// and a property type is even.
    pub fn new(
        set_id: u8,
        target: FilterTarget,
        ranges: Vec<RangeInclusive<u64>>,
    ) -> Result<Self, RangeFilterError> {
        if let Some(property_type) = target.property_type()
            && !property_type.is_multiple_of(2)
        {
            return Err(RangeFilterError::OddPropertyType(property_type));
        }
        if ranges.is_empty() {
            return Err(RangeFilterError::NoRanges);
        }
        let mut previous_end = 0;
        for range in &ranges {
            let (start, end) = (*range.start(), *range.end());
            if target == FilterTarget::PublisherPriority && start.max(end) > u64::from(u8::MAX) {
                return Err(RangeFilterError::PriorityOutOfRange);
            }
            if start > end {
                return Err(RangeFilterError::InvertedRange);
            }
            if start < previous_end {
                return Err(RangeFilterError::UnorderedRanges);
            }
            previous_end = end;
        }
        Ok(Self {
            set_id,
            target,
            ranges,
        })
    }

    pub fn set_id(&self) -> u8 {
        self.set_id
    }

    pub fn target(&self) -> FilterTarget {
        self.target
    }

    pub fn ranges(&self) -> &[RangeInclusive<u64>] {
        &self.ranges
    }

    fn contains(&self, value: u64) -> bool {
        self.ranges.iter().any(|range| range.contains(&value))
    }
}

/// What one Range Filter parameter asks for. Length 0 is `Remove`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RangeFilterChange {
    Set(RangeFilter),
    Remove(FilterKind),
}

impl RangeFilterChange {
    fn kind(&self) -> FilterKind {
        match self {
            Self::Set(filter) => filter.target.kind(),
            Self::Remove(kind) => *kind,
        }
    }

    /// The parameter value from Length on (§8.6); the caller writes the type.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no session encodes Range Filters yet")
    )]
    pub(crate) fn encode_value(&self, buf: &mut impl BufMut) {
        let Self::Set(filter) = self else {
            put_vi64(buf, 0);
            return;
        };
        let mut value = vec![filter.set_id];
        if let Some(property_type) = filter.target.property_type() {
            put_vi64(&mut value, property_type);
        }
        let mut previous_end = 0;
        for (index, range) in filter.ranges.iter().enumerate() {
            let (start, end) = (*range.start(), *range.end());
            put_vi64(&mut value, start - previous_end);
            let open_ended = end == u64::MAX && index + 1 == filter.ranges.len();
            if !open_ended {
                put_vi64(&mut value, end - start);
            }
            previous_end = end;
        }
        put_vi64(buf, value.len() as u64);
        buf.put_slice(&value);
    }

    /// Reads what `encode_value` writes, for the parameter type `kind`. The
    /// open end of a publisher priority range reads as 255.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no session decodes Range Filters yet")
    )]
    pub(crate) fn decode_value(
        kind: FilterKind,
        buf: &mut impl Buf,
    ) -> Result<Self, RangeFilterDecodeError> {
        let mut value = get_length_prefixed(buf)?;
        if value.is_empty() {
            return Ok(Self::Remove(kind));
        }
        let set_id = get_u8(&mut value)?;
        // A property filter holding only its SetID has no range either.
        if value.is_empty() {
            return Err(RangeFilterError::NoRanges.into());
        }
        let target = match kind {
            FilterKind::SubgroupId => FilterTarget::SubgroupId,
            FilterKind::ObjectId => FilterTarget::ObjectId,
            FilterKind::PublisherPriority => FilterTarget::PublisherPriority,
            FilterKind::ObjectProperty => FilterTarget::ObjectProperty(get_vi64(&mut value)?),
            FilterKind::TrackProperty => FilterTarget::TrackProperty(get_vi64(&mut value)?),
        };
        let open_end = match target {
            FilterTarget::PublisherPriority => u64::from(u8::MAX),
            _ => u64::MAX,
        };
        let add = |base: u64, delta: u64| {
            base.checked_add(delta)
                .ok_or(RangeFilterError::DeltaOverflow)
        };
        let mut ranges = Vec::new();
        let mut previous_end = 0;
        while !value.is_empty() {
            let start = add(previous_end, get_vi64(&mut value)?)?;
            let end = if value.is_empty() {
                open_end
            } else {
                add(start, get_vi64(&mut value)?)?
            };
            ranges.push(start..=end);
            previous_end = end;
        }
        Ok(Self::Set(RangeFilter::new(set_id, target, ranges)?))
    }
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "no session decodes Range Filters yet")
)]
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum RangeFilterDecodeError {
    /// The bytes are not a Range Filter parameter: the session closes.
    #[error("malformed range filter: {0}")]
    Malformed(#[from] DecodeError),
    /// The request is refused with INVALID_FILTER.
    #[error("invalid range filter: {0}")]
    Invalid(#[from] RangeFilterError),
}

/// The object fields Range Filters read.
#[derive(Debug, Clone, Copy)]
pub struct FilterableObject<'a> {
    /// `None` for a datagram, which passes no Subgroup ID filter.
    pub subgroup_id: Option<u64>,
    pub object_id: u64,
    pub publisher_priority: u8,
    pub properties: &'a ExtensionHeaders,
}

/// The Range Filters in force on one request.
///
/// Filters of one SetID are ANDed and the SetIDs are ORed (§3.3.2). Object
/// filters and Track Property filters are evaluated apart, each with its own
/// sets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RangeFilters {
    // Both sorted by (SetID, target), so the filters of a set are adjacent.
    object: Vec<RangeFilter>,
    track: Vec<RangeFilter>,
}

impl RangeFilters {
    /// Fails when a set filters one target twice.
    pub fn new(filters: Vec<RangeFilter>) -> Result<Self, RangeFilterError> {
        let (mut track, mut object): (Vec<_>, Vec<_>) = filters
            .into_iter()
            .partition(|filter| filter.target.kind() == FilterKind::TrackProperty);
        for filters in [&mut object, &mut track] {
            filters.sort_by_key(|filter| (filter.set_id, filter.target));
            if let Some(pair) = filters
                .windows(2)
                .find(|pair| (pair[0].set_id, pair[0].target) == (pair[1].set_id, pair[1].target))
            {
                return Err(RangeFilterError::Repeated {
                    set_id: pair[0].set_id,
                    target: pair[0].target,
                });
            }
        }
        Ok(Self { object, track })
    }

    pub fn is_empty(&self) -> bool {
        self.object.is_empty() && self.track.is_empty()
    }

    /// The number MAX_FILTER_RANGES limits (§9.1.6).
    pub fn range_count(&self) -> usize {
        self.iter().map(|filter| filter.ranges.len()).sum()
    }

    pub fn iter(&self) -> impl Iterator<Item = &RangeFilter> {
        self.object.iter().chain(&self.track)
    }

    /// Replaces every filter of each kind the update names; the others stay.
    pub fn apply(&mut self, update: RangeFilterUpdate) {
        for (filters, replacements) in [
            (&mut self.object, update.filters.object),
            (&mut self.track, update.filters.track),
        ] {
            filters.retain(|filter| !update.kinds.contains(&filter.target.kind()));
            filters.extend(replacements);
            filters.sort_by_key(|filter| (filter.set_id, filter.target));
        }
    }

    /// Whether the object passes the object filters. An object without a
    /// filtered property does not pass that filter. Does not allocate.
    pub fn matches(&self, object: &FilterableObject<'_>) -> bool {
        any_set_passes(&self.object, |filter| {
            let value = match filter.target {
                FilterTarget::SubgroupId => object.subgroup_id,
                FilterTarget::ObjectId => Some(object.object_id),
                FilterTarget::PublisherPriority => Some(u64::from(object.publisher_priority)),
                FilterTarget::ObjectProperty(property_type) => {
                    property_value(object.properties.key_value_pairs.iter(), property_type)
                }
                FilterTarget::TrackProperty(_) => None,
            };
            value.is_some_and(|value| filter.contains(value))
        })
    }

    /// Whether the track passes the Track Property filters.
    pub fn matches_track(&self, properties: &TrackProperties) -> bool {
        any_set_passes(&self.track, |filter| {
            filter
                .target
                .property_type()
                .and_then(|property_type| {
                    property_value(
                        properties.entries().iter().map(|entry| &entry.pair),
                        property_type,
                    )
                })
                .is_some_and(|value| filter.contains(value))
        })
    }
}

/// The filter parameters of one REQUEST_UPDATE.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RangeFilterUpdate {
    kinds: Vec<FilterKind>,
    filters: RangeFilters,
}

impl RangeFilterUpdate {
    /// A kind both removed and set ends up with the filters set.
    pub fn new(changes: Vec<RangeFilterChange>) -> Result<Self, RangeFilterError> {
        let kinds = changes.iter().map(RangeFilterChange::kind).collect();
        let filters = changes
            .into_iter()
            .filter_map(|change| match change {
                RangeFilterChange::Set(filter) => Some(filter),
                RangeFilterChange::Remove(_) => None,
            })
            .collect();
        Ok(Self {
            kinds,
            filters: RangeFilters::new(filters)?,
        })
    }
}

/// No filter passes everything; otherwise every filter of some SetID must pass.
fn any_set_passes(filters: &[RangeFilter], passes: impl Fn(&RangeFilter) -> bool) -> bool {
    filters.is_empty()
        || filters
            .chunk_by(|left, right| left.set_id == right.set_id)
            .any(|set| set.iter().all(&passes))
}

/// The first value of an even property type, in the list and then inside
/// Immutable Properties (§12.7), found without allocating.
fn property_value<'a>(
    pairs: impl Iterator<Item = &'a KeyValuePair> + Clone,
    property_type: u64,
) -> Option<u64> {
    let listed = pairs.clone().find_map(|pair| match pair.value {
        VariantType::Even(value) if pair.key == property_type => Some(value),
        _ => None,
    });
    listed.or_else(|| {
        pairs
            .filter_map(|pair| match pair {
                KeyValuePair {
                    key: IMMUTABLE_PROPERTIES,
                    value: VariantType::Odd(contents),
                } => immutable_value(contents, property_type),
                _ => None,
            })
            .next()
    })
}

/// `None` also for contents that are not Key-Value-Pairs, as
/// `TrackProperties` reads them.
fn immutable_value(mut contents: &[u8], property_type: u64) -> Option<u64> {
    let mut key = 0u64;
    let mut found = None;
    while !contents.is_empty() {
        key = key.checked_add(get_vi64(&mut contents).ok()?)?;
        // The value of an even type, the length of an odd one.
        let number = get_vi64(&mut contents).ok()?;
        if !key.is_multiple_of(2) {
            let length = u16::try_from(number).ok()?;
            contents = contents.get(usize::from(length)..)?;
        } else if key == property_type {
            found = found.or(Some(number));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::single_range_in_vec_init,
        reason = "a filter may hold one range"
    )]

    use bytes::{Bytes, BytesMut};

    use super::*;

    fn filter(set_id: u8, target: FilterTarget, ranges: &[RangeInclusive<u64>]) -> RangeFilter {
        RangeFilter::new(set_id, target, ranges.to_vec()).unwrap()
    }

    fn encode(change: &RangeFilterChange) -> BytesMut {
        let mut buf = BytesMut::new();
        change.encode_value(&mut buf);
        buf
    }

    fn decode(
        kind: FilterKind,
        mut bytes: &[u8],
    ) -> Result<RangeFilterChange, RangeFilterDecodeError> {
        RangeFilterChange::decode_value(kind, &mut bytes)
    }

    fn invalid(error: RangeFilterError) -> Result<RangeFilterChange, RangeFilterDecodeError> {
        Err(RangeFilterDecodeError::Invalid(error))
    }

    #[test]
    fn the_spec_example_encodes_as_deltas() {
        // Arrange: §8.6, ranges 3-5 and 10-15 are 3, 2, 5, 5
        let change = RangeFilterChange::Set(filter(7, FilterTarget::ObjectId, &[3..=5, 10..=15]));

        // Act
        let encoded = encode(&change);

        // Assert: Length, SetID, deltas
        assert_eq!(encoded.as_ref(), [5, 7, 3, 2, 5, 5]);
        assert_eq!(decode(FilterKind::ObjectId, &encoded), Ok(change));
    }

    #[test]
    fn an_open_end_leaves_out_the_last_end() {
        // Arrange
        let change = RangeFilterChange::Set(filter(
            0,
            FilterTarget::ObjectProperty(0x0C),
            &[3..=u64::MAX],
        ));

        // Act
        let encoded = encode(&change);

        // Assert: Length, SetID, Property Type, Start
        assert_eq!(encoded.as_ref(), [3, 0, 0x0C, 3]);
        assert_eq!(decode(FilterKind::ObjectProperty, &encoded), Ok(change));
    }

    #[test]
    fn an_open_priority_range_reads_as_ending_at_255() {
        // Act
        let decoded = decode(FilterKind::PublisherPriority, &[2, 0, 7]);

        // Assert
        assert_eq!(
            decoded,
            Ok(RangeFilterChange::Set(filter(
                0,
                FilterTarget::PublisherPriority,
                &[7..=255]
            )))
        );
    }

    #[test]
    fn length_zero_removes_the_filter() {
        // Act
        let encoded = encode(&RangeFilterChange::Remove(FilterKind::SubgroupId));

        // Assert
        assert_eq!(encoded.as_ref(), [0]);
        assert_eq!(
            decode(FilterKind::SubgroupId, &encoded),
            Ok(RangeFilterChange::Remove(FilterKind::SubgroupId))
        );
    }

    #[test]
    fn a_value_without_a_range_is_an_invalid_filter() {
        for (kind, bytes) in [
            (FilterKind::ObjectId, &[1, 0][..]),
            (FilterKind::ObjectProperty, &[1, 0][..]),
            (FilterKind::TrackProperty, &[2, 0, 0x0C][..]),
        ] {
            // Act / Assert
            assert_eq!(decode(kind, bytes), invalid(RangeFilterError::NoRanges));
        }
    }

    #[test]
    fn a_delta_past_the_largest_integer_is_an_invalid_filter() {
        // Arrange: Start 1, End delta 2^64-1
        let mut bytes = vec![11, 0, 1, 0xFF];
        bytes.extend([0xFF; 8]);

        // Act / Assert
        assert_eq!(
            decode(FilterKind::ObjectId, &bytes),
            invalid(RangeFilterError::DeltaOverflow)
        );
    }

    #[test]
    fn a_priority_above_255_is_an_invalid_filter() {
        // Arrange: Start 256, open end; vi64 0x81 0x00 is 256
        let bytes = [3, 0, 0x81, 0x00];

        // Act / Assert
        assert_eq!(
            decode(FilterKind::PublisherPriority, &bytes),
            invalid(RangeFilterError::PriorityOutOfRange)
        );
    }

    #[test]
    fn an_odd_property_type_is_an_invalid_filter() {
        for kind in [FilterKind::ObjectProperty, FilterKind::TrackProperty] {
            // Act / Assert
            assert_eq!(
                decode(kind, &[3, 0, 0x0B, 1]),
                invalid(RangeFilterError::OddPropertyType(0x0B))
            );
        }
    }

    #[test]
    fn truncated_bytes_are_malformed() {
        for (kind, bytes) in [
            (FilterKind::ObjectId, &[][..]),
            (FilterKind::ObjectId, &[3, 0, 1][..]),
            (FilterKind::ObjectId, &[2, 0, 0x80][..]),
            (FilterKind::ObjectProperty, &[2, 0, 0x80][..]),
        ] {
            // Act
            let decoded = decode(kind, bytes);

            // Assert
            assert!(
                matches!(decoded, Err(RangeFilterDecodeError::Malformed(_))),
                "{bytes:?}: {decoded:?}"
            );
        }
    }

    #[test]
    fn the_constructor_refuses_ranges_the_deltas_cannot_express() {
        #[allow(clippy::reversed_empty_ranges, reason = "the case under test")]
        let cases = [
            (vec![], RangeFilterError::NoRanges),
            (vec![5..=3], RangeFilterError::InvertedRange),
            (vec![3..=5, 4..=9], RangeFilterError::UnorderedRanges),
        ];
        for (ranges, error) in cases {
            // Act / Assert
            assert_eq!(
                RangeFilter::new(0, FilterTarget::ObjectId, ranges),
                Err(error)
            );
        }
    }

    #[test]
    fn a_set_filtering_one_target_twice_is_refused() {
        // Arrange
        let first = filter(1, FilterTarget::ObjectProperty(2), &[0..=1]);
        let second = filter(1, FilterTarget::ObjectProperty(2), &[5..=6]);

        // Act
        let result = RangeFilters::new(vec![first, second]);

        // Assert
        assert_eq!(
            result,
            Err(RangeFilterError::Repeated {
                set_id: 1,
                target: FilterTarget::ObjectProperty(2)
            })
        );
    }

    #[test]
    fn every_range_of_every_filter_counts() {
        // Arrange
        let filters = RangeFilters::new(vec![
            filter(0, FilterTarget::ObjectId, &[0..=0, 2..=3]),
            filter(1, FilterTarget::TrackProperty(2), &[1..=1]),
        ])
        .unwrap();

        // Act / Assert
        assert_eq!(filters.range_count(), 3);
    }

    #[test]
    fn malformed_immutable_properties_are_not_read() {
        // Arrange: property 0x0C = 1, then a truncated pair
        let properties = ExtensionHeaders::from_immutable_extensions(vec![Bytes::from_static(&[
            0x0C, 0x01, 0x02,
        ])]);
        let filters = RangeFilters::new(vec![filter(
            0,
            FilterTarget::ObjectProperty(0x0C),
            &[0..=u64::MAX],
        )])
        .unwrap();

        // Act
        let matched = filters.matches(&FilterableObject {
            subgroup_id: None,
            object_id: 0,
            publisher_priority: 0,
            properties: &properties,
        });

        // Assert
        assert!(!matched);
    }

    mod properties {
        use proptest::{
            collection::{btree_map, vec},
            option,
            prelude::*,
            sample::select,
        };

        use super::*;
        use crate::modules::moqt::version::draft18::codec::put_key_value_pairs;

        const KINDS: [FilterKind; 5] = [
            FilterKind::SubgroupId,
            FilterKind::ObjectId,
            FilterKind::PublisherPriority,
            FilterKind::ObjectProperty,
            FilterKind::TrackProperty,
        ];

        /// Small values so that ranges and objects meet, and the edges.
        fn number() -> impl Strategy<Value = u64> {
            prop_oneof![
                4 => 0u64..8,
                1 => 253u64..258,
                1 => select(vec![u64::MAX - 1, u64::MAX]),
                1 => any::<u64>(),
            ]
        }

        fn priority() -> impl Strategy<Value = u64> {
            prop_oneof![0u64..8, 250u64..=255]
        }

        fn target() -> impl Strategy<Value = FilterTarget> {
            let property_type = || select(vec![2u64, 0x0C, 0x4000]);
            prop_oneof![
                Just(FilterTarget::SubgroupId),
                Just(FilterTarget::ObjectId),
                Just(FilterTarget::PublisherPriority),
                property_type().prop_map(FilterTarget::ObjectProperty),
                property_type().prop_map(FilterTarget::TrackProperty),
            ]
        }

        /// Sorted bounds paired up; a bound left over starts an open range.
        fn ranges(
            bound: impl Strategy<Value = u64>,
            open_end: u64,
        ) -> impl Strategy<Value = Vec<RangeInclusive<u64>>> {
            vec(bound, 1..6).prop_map(move |mut bounds| {
                bounds.sort_unstable();
                bounds
                    .chunks(2)
                    .map(|pair| pair[0]..=pair.get(1).copied().unwrap_or(open_end))
                    .collect()
            })
        }

        fn range_filter() -> impl Strategy<Value = RangeFilter> {
            (select(vec![0u8, 1, 2, 255]), target()).prop_flat_map(|(set_id, target)| {
                let ranges = match target {
                    FilterTarget::PublisherPriority => ranges(priority(), 255).boxed(),
                    _ => ranges(number(), u64::MAX).boxed(),
                };
                ranges.prop_map(move |ranges| RangeFilter::new(set_id, target, ranges).unwrap())
            })
        }

        /// Filters no two of which repeat a (SetID, target).
        fn filters() -> impl Strategy<Value = Vec<RangeFilter>> {
            vec(range_filter(), 0..5).prop_map(|filters| {
                let mut unique: Vec<RangeFilter> = Vec::new();
                for filter in filters {
                    if !unique
                        .iter()
                        .any(|other| (other.set_id, other.target) == (filter.set_id, filter.target))
                    {
                        unique.push(filter);
                    }
                }
                unique
            })
        }

        fn property_map() -> impl Strategy<Value = std::collections::BTreeMap<u64, u64>> {
            btree_map(select(vec![2u64, 0x0C, 0x4000]), number(), 0..3)
        }

        /// The listed pairs, then the same kind of pairs inside Immutable
        /// Properties.
        fn pairs(
            listed: &std::collections::BTreeMap<u64, u64>,
            immutable: &std::collections::BTreeMap<u64, u64>,
        ) -> Vec<KeyValuePair> {
            let immutable: Vec<KeyValuePair> = immutable
                .iter()
                .map(|(key, value)| KeyValuePair::even(*key, *value))
                .collect();
            let mut contents = BytesMut::new();
            put_key_value_pairs(&mut contents, &immutable).unwrap();
            std::iter::once(KeyValuePair::odd(IMMUTABLE_PROPERTIES, contents.freeze()))
                .chain(
                    listed
                        .iter()
                        .map(|(key, value)| KeyValuePair::even(*key, *value)),
                )
                .collect()
        }

        /// §3.3.2 as written: SetID=0 OR ... OR SetID=255, each the AND of
        /// the filters carrying it.
        fn formula(filters: &[&RangeFilter], value: impl Fn(FilterTarget) -> Option<u64>) -> bool {
            filters.is_empty()
                || (0..=u8::MAX).any(|set_id| {
                    let mut set = filters
                        .iter()
                        .filter(|filter| filter.set_id == set_id)
                        .peekable();
                    set.peek().is_some()
                        && set.all(|filter| {
                            value(filter.target).is_some_and(|value| {
                                filter.ranges.iter().any(|range| range.contains(&value))
                            })
                        })
                })
        }

        proptest! {
            #[test]
            fn a_change_reads_back(
                change in prop_oneof![
                    range_filter().prop_map(RangeFilterChange::Set),
                    select(KINDS.to_vec()).prop_map(RangeFilterChange::Remove),
                ],
            ) {
                // Arrange
                let mut bytes = encode(&change);
                bytes.put_u8(0xAB);
                let mut buf = bytes.freeze();

                // Act
                let decoded = RangeFilterChange::decode_value(change.kind(), &mut buf);

                // Assert: the value ends where Length says
                prop_assert_eq!(decoded, Ok(change));
                prop_assert_eq!(buf.as_ref(), [0xAB]);
            }

            #[test]
            fn matching_is_the_formula_of_the_draft(
                filters in filters(),
                subgroup_id in option::of(number()),
                object_id in number(),
                publisher_priority in any::<u8>(),
                listed in property_map(),
                immutable in property_map(),
            ) {
                // Arrange
                let properties = ExtensionHeaders::new(pairs(&listed, &immutable));
                let track_properties = TrackProperties::from_pairs(pairs(&listed, &immutable));
                let property =
                    |key| listed.get(&key).or_else(|| immutable.get(&key)).copied();
                let (track, object): (Vec<_>, Vec<_>) = filters
                    .iter()
                    .partition(|filter| filter.target.kind() == FilterKind::TrackProperty);
                let filters = RangeFilters::new(filters.clone()).unwrap();

                // Act
                let object_matched = filters.matches(&FilterableObject {
                    subgroup_id,
                    object_id,
                    publisher_priority,
                    properties: &properties,
                });
                let track_matched = filters.matches_track(&track_properties);

                // Assert
                let expected_object = formula(&object, |target| match target {
                    FilterTarget::SubgroupId => subgroup_id,
                    FilterTarget::ObjectId => Some(object_id),
                    FilterTarget::PublisherPriority => Some(u64::from(publisher_priority)),
                    FilterTarget::ObjectProperty(key) => property(key),
                    FilterTarget::TrackProperty(_) => None,
                });
                let expected_track = formula(&track, |target| {
                    target.property_type().and_then(property)
                });
                prop_assert_eq!(object_matched, expected_object);
                prop_assert_eq!(track_matched, expected_track);
            }

            #[test]
            fn an_update_replaces_the_kinds_it_names(
                before in filters(),
                set in filters(),
                removed in vec(select(KINDS.to_vec()), 0..3),
            ) {
                // Arrange
                let named: Vec<FilterKind> = set
                    .iter()
                    .map(|filter| filter.target.kind())
                    .chain(removed.iter().copied())
                    .collect();
                let expected: Vec<RangeFilter> = before
                    .iter()
                    .filter(|filter| !named.contains(&filter.target.kind()))
                    .chain(&set)
                    .cloned()
                    .collect();
                let changes = removed
                    .into_iter()
                    .map(RangeFilterChange::Remove)
                    .chain(set.into_iter().map(RangeFilterChange::Set))
                    .collect();
                let mut filters = RangeFilters::new(before).unwrap();

                // Act
                filters.apply(RangeFilterUpdate::new(changes).unwrap());

                // Assert
                prop_assert_eq!(filters, RangeFilters::new(expected).unwrap());
            }
        }
    }
}
