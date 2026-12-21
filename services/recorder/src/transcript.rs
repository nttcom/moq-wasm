use std::collections::BTreeMap;

use anyhow::Result;
use serde_json::Value;

use crate::archive_reader::StoredRecording;

pub(crate) const TRANSCRIPT_TRACK_NAME: &str = "transcript";

/// A recording's transcript records (`{"M": <ms>, "data": {"speaker", "text", ...}}`), deduplicated and sorted by `M`.
pub(crate) async fn records(recording: &StoredRecording) -> Result<Vec<(u64, Value)>> {
    let mut records = BTreeMap::new();
    for track in recording
        .transcriber
        .iter()
        .filter(|track| track.name == TRANSCRIPT_TRACK_NAME)
    {
        let documents: Vec<Vec<Value>> = recording
            .documents(track, |payload| serde_json::from_slice(payload))
            .await?;
        for record in documents.into_iter().flatten() {
            if let Some(m) = record["M"].as_u64() {
                records.insert((m, record.to_string()), record);
            }
        }
    }
    Ok(records
        .into_iter()
        .map(|((m, _), record)| (m, record))
        .collect())
}
