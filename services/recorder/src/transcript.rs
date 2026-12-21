use std::collections::BTreeMap;

use anyhow::Result;
use serde_json::Value;

use crate::{archive_reader::StoredRecording, vod::documents};

pub(crate) const TRANSCRIPT_TRACK_NAME: &str = "transcript";

/// A recording's transcript records (`{"M": <ms>, "data": {"speaker", "text", ...}}`), deduplicated and sorted by `M`.
pub(crate) async fn records(recording: &StoredRecording) -> Result<Vec<Value>> {
    let mut records = BTreeMap::new();
    for track in recording
        .transcriber
        .iter()
        .filter(|track| track.name == TRANSCRIPT_TRACK_NAME)
    {
        let documents: Vec<Vec<Value>> =
            documents(recording, track, |payload| serde_json::from_slice(payload)).await?;
        for record in documents.into_iter().flatten() {
            if let Some(m) = record["M"].as_u64() {
                records.insert((m, record.to_string()), record);
            }
        }
    }
    Ok(records.into_values().collect())
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct TranscriptLine {
    pub(crate) speaker: String,
    pub(crate) m_ms: u64,
    pub(crate) text: String,
}

/// Records without a speaker, text or `M` are skipped.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn lines(records: &[Value]) -> Vec<TranscriptLine> {
    records
        .iter()
        .filter_map(|record| {
            let speaker = record["data"]["speaker"].as_str()?;
            let m_ms = record["M"].as_u64()?;
            let text = record["data"]["text"].as_str()?;
            Some(TranscriptLine {
                speaker: speaker.to_string(),
                m_ms,
                text: text.to_string(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::transcript_record;

    #[test]
    fn lines_skips_records_without_a_speaker_and_keeps_order() {
        // Arrange
        let records = vec![
            transcript_record(2_000, "bob"),
            json!({ "M": 1_500, "data": { "text": "no speaker" } }),
            transcript_record(1_000, "alice"),
        ];

        // Act
        let lines = lines(&records);

        // Assert
        assert_eq!(lines.len(), 2);
        assert_eq!(
            (
                lines[0].speaker.as_str(),
                lines[0].m_ms,
                lines[0].text.as_str()
            ),
            ("bob", 2_000, "bob at 2000")
        );
        assert_eq!(
            (
                lines[1].speaker.as_str(),
                lines[1].m_ms,
                lines[1].text.as_str()
            ),
            ("alice", 1_000, "alice at 1000")
        );
    }
}
