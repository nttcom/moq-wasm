use moqt::subscribe::{FilterTarget, RangeFilter, RangeFilters};
use pyo3::{exceptions::PyValueError, prelude::*, types::PyString};

/// The attributes of `moq_wasm.RangeFilter`.
#[derive(FromPyObject)]
struct PyRangeFilter<'py> {
    on: Bound<'py, PyAny>,
    ranges: Vec<(u64, Option<u64>)>,
    set_id: u8,
}

/// `moq_wasm.RangeFilter`s as the Range Filters of `moqt`.
pub(crate) fn parse_range_filters(filters: &[Bound<'_, PyAny>]) -> PyResult<RangeFilters> {
    let filters = filters
        .iter()
        .map(|filter| {
            let filter: PyRangeFilter = filter.extract().map_err(invalid)?;
            let target = target(&filter.on)?;
            RangeFilter::from_bounds(filter.set_id, target, filter.ranges).map_err(invalid)
        })
        .collect::<PyResult<_>>()?;
    RangeFilters::new(filters).map_err(invalid)
}

/// A name, or a `moq_wasm.ObjectProperty`.
fn target(on: &Bound<'_, PyAny>) -> PyResult<FilterTarget> {
    let Ok(name) = on.cast::<PyString>() else {
        let property_type = on
            .getattr("property_type")
            .and_then(|property_type| property_type.extract())
            .map_err(invalid)?;
        return Ok(FilterTarget::ObjectProperty(property_type));
    };
    match name.to_str()? {
        "subgroup_id" => Ok(FilterTarget::SubgroupId),
        "object_id" => Ok(FilterTarget::ObjectId),
        "priority" => Ok(FilterTarget::PublisherPriority),
        other => Err(invalid(format!("unknown target: {other}"))),
    }
}

fn invalid(error: impl std::fmt::Display) -> PyErr {
    PyValueError::new_err(format!("invalid range filter: {error}"))
}
