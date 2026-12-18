use broadcast::selection::{BitratePreference, TrackFields, TrackQuery, select_track};
use msf::{Catalog, InitData, InitDataType, KnownPackaging, Track};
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
    if matches!(prefer, Some(BitratePreference::Highest)) {
        // Python's `max` picks the first of equally highest bitrates, while `select_track` keeps
        // the last.
        let index = select_track(tracks.iter().rev().map(fields), &query)?;
        return Some(tracks.len() - 1 - index);
    }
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

/// The Base64 data of the inline `initDataList` entry `init_ref` names.
#[pyfunction]
pub(crate) fn catalog_init_data(
    init_data_list: &str,
    init_ref: Option<String>,
) -> PyResult<Option<String>> {
    let Some(init_ref) = init_ref else {
        return Ok(None);
    };
    let entries = serde_json::from_str::<serde_json::Value>(init_data_list)
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    let Some(entries) = entries.as_array() else {
        return Ok(None);
    };
    let entries = entries
        .iter()
        .filter_map(|entry| {
            let entry = entry.as_object()?;
            let id = entry.get("id")?.as_str()?.to_string();
            let r#type: InitDataType = serde_json::from_value(entry.get("type")?.clone()).ok()?;
            let data = match entry.get("data") {
                Some(serde_json::Value::String(data)) => data.clone(),
                None => String::new(),
                Some(_) => return None,
            };
            Some(InitData { id, r#type, data })
        })
        .collect();
    let catalog = Catalog {
        version: None,
        generated_at: None,
        is_complete: None,
        tracks: Vec::new(),
        init_data_list: Some(entries),
    };
    let mut track = Track::new("", KnownPackaging::Loc, true);
    track.init_ref = Some(init_ref);
    Ok(catalog.init_data(&track).map(str::to_owned))
}
