use broadcast::selection::{BitratePreference, TrackFields, TrackQuery, select_track};
use msf::Catalog;
use pyo3::{exceptions::PyValueError, prelude::*, types::PyBytes};

#[pyfunction]
pub(crate) fn parse_catalog<'py>(py: Python<'py>, payload: &[u8]) -> PyResult<Bound<'py, PyAny>> {
    Catalog::parse(payload).map_err(|error| PyValueError::new_err(error.to_string()))?;
    py.import("json")?
        .call_method1("loads", (PyBytes::new(py, payload),))
}

type CatalogTrackFields = (Option<String>, Option<String>, Option<String>, Option<u64>);

/// The index of the track `query` fields pick, or `None` when none matches.
#[pyfunction]
#[pyo3(signature = (tracks, *, role = None, packaging = None, codec = None, prefer = None))]
pub(crate) fn select_catalog_track(
    tracks: Vec<CatalogTrackFields>,
    role: Option<String>,
    packaging: Option<String>,
    codec: Option<String>,
    prefer: Option<String>,
) -> Option<usize> {
    let prefer = match prefer.as_deref() {
        Some("lowest_bitrate") => Some(BitratePreference::Lowest),
        Some("highest_bitrate") => Some(BitratePreference::Highest),
        _ => None,
    };
    let query = TrackQuery {
        role: role.as_deref(),
        packaging: packaging.as_deref(),
        codec: codec.as_deref(),
        prefer,
    };
    select_track(tracks.iter().map(fields), &query)
}

fn fields((role, packaging, codec, bitrate): &CatalogTrackFields) -> TrackFields<'_> {
    TrackFields {
        role: role.as_deref(),
        packaging: packaging.as_deref(),
        codec: codec.as_deref(),
        bitrate: *bitrate,
    }
}
