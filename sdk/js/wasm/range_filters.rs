//! `MoqRangeFilter[]` of `moq-wasm` as the Range Filters of `moqt`.

use moqt::subscribe::{FilterTarget, RangeFilter, RangeFilterError, RangeFilters};
use serde::Deserialize;

/// One `MoqRangeFilter`; TypeScript has checked its numbers and writes a
/// range without an end as `[start, undefined]`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RangeFilterInput {
    on: FilterOn,
    ranges: Vec<(u64, Option<u64>)>,
    #[serde(default)]
    set_id: u8,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
enum FilterOn {
    SubgroupId,
    ObjectId,
    Priority,
    ObjectProperty(u64),
}

pub(crate) fn range_filters(
    inputs: Vec<RangeFilterInput>,
) -> Result<RangeFilters, RangeFilterError> {
    let filters = inputs
        .into_iter()
        .map(|input| {
            let target = match input.on {
                FilterOn::SubgroupId => FilterTarget::SubgroupId,
                FilterOn::ObjectId => FilterTarget::ObjectId,
                FilterOn::Priority => FilterTarget::PublisherPriority,
                FilterOn::ObjectProperty(property_type) => {
                    FilterTarget::ObjectProperty(property_type)
                }
            };
            RangeFilter::from_bounds(input.set_id, target, input.ranges)
        })
        .collect::<Result<_, _>>()?;
    RangeFilters::new(filters)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::single_range_in_vec_init,
        reason = "a filter may hold one range"
    )]

    use super::*;

    fn input(on: FilterOn, ranges: &[(u64, Option<u64>)]) -> RangeFilterInput {
        RangeFilterInput {
            on,
            ranges: ranges.to_vec(),
            set_id: 0,
        }
    }

    #[test]
    fn an_omitted_end_has_no_upper_bound() {
        // Arrange
        let inputs = vec![
            input(FilterOn::Priority, &[(10, None)]),
            input(
                FilterOn::ObjectProperty(0x0C),
                &[(0, Some(40)), (128, None)],
            ),
        ];

        // Act
        let filters = range_filters(inputs).unwrap();

        // Assert
        let expected = RangeFilters::new(vec![
            RangeFilter::new(0, FilterTarget::PublisherPriority, vec![10..=255]).unwrap(),
            RangeFilter::new(
                0,
                FilterTarget::ObjectProperty(0x0C),
                vec![0..=40, 128..=u64::MAX],
            )
            .unwrap(),
        ])
        .unwrap();
        assert_eq!(filters, expected);
    }

    #[test]
    fn a_reversed_range_is_refused() {
        // Act
        let filters = range_filters(vec![input(FilterOn::ObjectId, &[(5, Some(3))])]);

        // Assert
        assert_eq!(filters, Err(RangeFilterError::InvertedRange));
    }
}
