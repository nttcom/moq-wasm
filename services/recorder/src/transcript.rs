use std::collections::{BTreeMap, HashSet};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::archive_reader::StoredRecording;

pub(crate) const TRANSCRIPT_FILE_NAME: &str = "transcript.json";
pub(crate) const TRANSCRIPT_TRACK_NAME: &str = "transcript";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Transcript {
    pub(crate) version: u32,
    pub(crate) asr: String,
    pub(crate) origin_unix_us: u64,
    pub(crate) segments: Vec<TranscriptSegment>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct TranscriptSegment {
    pub(crate) speaker: String,
    pub(crate) start_ms: u64,
    pub(crate) end_ms: u64,
    pub(crate) text: String,
}

/// A transcript's records (`{"M": <ms>, "data": {"speaker", "text"}}`),
/// sorted by `M` with the speaker reduced to its path below `room`. Equal
/// starts keep the order of `segments`.
pub(crate) fn records_from_transcript(transcript: &Transcript, room: &str) -> Vec<(u64, Value)> {
    let mut records: Vec<(u64, Value)> = transcript
        .segments
        .iter()
        .map(|segment| {
            let speaker = segment
                .speaker
                .strip_prefix(room)
                .and_then(|rest| rest.strip_prefix('/'))
                .unwrap_or(&segment.speaker);
            let record = serde_json::json!({
                "M": segment.start_ms,
                "data": { "speaker": speaker, "text": segment.text },
            });
            (segment.start_ms, record)
        })
        .collect();
    records.sort_by_key(|(m, _)| *m);
    records
}

/// A recording's transcript records (`{"M": <ms>, "data": {"speaker", "text", ...}}`), deduplicated and sorted by `M`.
/// `None` when a track was left out (too large to read or cannot be parsed)
/// and no record is left.
pub(crate) async fn records(recording: &StoredRecording) -> Result<Option<Vec<(u64, Value)>>> {
    if let Some(transcript) = recording.transcript().await? {
        return Ok(Some(records_from_transcript(&transcript, &recording.room)));
    }
    let members: HashSet<&str> = recording
        .tracks
        .iter()
        .map(|track| track.source_namespace.as_str())
        .collect();
    let mut records = BTreeMap::new();
    let mut left_out = false;
    for track in recording
        .transcriber
        .iter()
        .filter(|track| track.name == TRANSCRIPT_TRACK_NAME)
    {
        let documents: Option<Vec<Vec<Value>>> = recording
            .documents(track, |payload| serde_json::from_slice(payload))
            .await?;
        let Some(documents) = documents else {
            left_out = true;
            continue;
        };
        for record in documents.into_iter().flatten() {
            if let (Some(m), Some(speaker)) =
                (record["M"].as_u64(), record["data"]["speaker"].as_str())
                && members.contains(format!("{}/{speaker}", recording.room).as_str())
            {
                records.insert((m, record.to_string()), record);
            }
        }
    }
    if records.is_empty() && left_out {
        return Ok(None);
    }
    Ok(Some(
        records
            .into_iter()
            .map(|((m, _), record)| (m, record))
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::{from_value, json, to_value};

    use super::*;

    #[test]
    fn a_transcript_keeps_its_json_shape() {
        // Arrange
        let transcript = Transcript {
            version: 1,
            asr: "cohere-transcribe-2".to_string(),
            origin_unix_us: 1_792_399_956_554_000,
            segments: vec![TranscriptSegment {
                speaker: "app/room/alice".to_string(),
                start_ms: 1_200,
                end_ms: 4_800,
                text: "こんにちは。".to_string(),
            }],
        };

        // Act
        let written = to_value(&transcript).unwrap().to_string();
        let read: Transcript = from_value(json!({
            "version": 1,
            "asr": "cohere-transcribe-2",
            "origin_unix_us": 1_792_399_956_554_000_u64,
            "segments": [{
                "speaker": "app/room/alice",
                "start_ms": 1_200,
                "end_ms": 4_800,
                "text": "こんにちは。",
            }],
        }))
        .unwrap();

        // Assert
        assert_eq!(
            written,
            concat!(
                r#"{"asr":"cohere-transcribe-2","origin_unix_us":1792399956554000,"segments":["#,
                r#"{"end_ms":4800,"speaker":"app/room/alice","start_ms":1200,"text":"こんにちは。"}],"#,
                r#""version":1}"#,
            )
        );
        assert_eq!(read, transcript);
    }

    #[tokio::test]
    async fn records_prefer_the_batch_transcript_over_the_live_track() {
        // Arrange: live transcriber records and a batch transcript whose segments are out of order
        let (store, recording) = crate::test_support::recorded_meeting_with_store(vec![json!([{
            "M": 1_000,
            "data": { "speaker": "alice", "text": "live" },
        }])])
        .await;
        store
            .write_transcript(
                &crate::test_support::room_record_key(),
                &Transcript {
                    version: 1,
                    asr: "cohere-transcribe-2".to_string(),
                    origin_unix_us: 0,
                    segments: vec![
                        TranscriptSegment {
                            speaker: "anon/room/bob".to_string(),
                            start_ms: 11_000,
                            end_ms: 12_000,
                            text: "batch two".to_string(),
                        },
                        TranscriptSegment {
                            speaker: "anon/room/alice".to_string(),
                            start_ms: 2_000,
                            end_ms: 3_000,
                            text: "batch one".to_string(),
                        },
                    ],
                },
            )
            .await
            .unwrap();

        // Act
        let records = records(&recording).await.unwrap().unwrap();

        // Assert: the batch segments become live-shaped records, sorted by M, with the speaker's last path element
        assert_eq!(
            records,
            vec![
                (
                    2_000,
                    json!({ "M": 2_000, "data": { "speaker": "alice", "text": "batch one" } })
                ),
                (
                    11_000,
                    json!({ "M": 11_000, "data": { "speaker": "bob", "text": "batch two" } })
                ),
            ]
        );
    }

    #[test]
    fn records_from_transcript_keep_spoken_order_for_equal_starts() {
        // Arrange: two segments share a start, and the later spoken text sorts first
        let transcript = Transcript {
            version: 1,
            asr: "cohere-transcribe-2".to_string(),
            origin_unix_us: 0,
            segments: vec![
                TranscriptSegment {
                    speaker: "anon/room/alice".to_string(),
                    start_ms: 5_000,
                    end_ms: 5_500,
                    text: "z spoken first".to_string(),
                },
                TranscriptSegment {
                    speaker: "anon/room/alice".to_string(),
                    start_ms: 5_000,
                    end_ms: 5_800,
                    text: "a spoken second".to_string(),
                },
            ],
        };

        // Act
        let records = records_from_transcript(&transcript, "app/room");

        // Assert: the records keep the segment order
        let texts: Vec<_> = records
            .iter()
            .map(|(_, record)| record["data"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts, ["z spoken first", "a spoken second"]);
    }

    #[tokio::test]
    async fn records_read_the_live_track_without_a_batch_transcript() {
        // Arrange: live transcriber records out of order
        let recording = crate::test_support::recorded_meeting(vec![json!([
            crate::test_support::transcript_record(1_500, "alice"),
            crate::test_support::transcript_record(1_000, "alice"),
        ])])
        .await;

        // Act
        let records = records(&recording).await.unwrap().unwrap();

        // Assert: the live records are returned sorted by M
        assert_eq!(
            records,
            vec![
                (
                    1_000,
                    crate::test_support::transcript_record(1_000, "alice")
                ),
                (
                    1_500,
                    crate::test_support::transcript_record(1_500, "alice")
                ),
            ]
        );
    }

    #[tokio::test]
    async fn a_transcript_track_too_large_to_read_is_not_an_empty_transcript() {
        // Arrange: the only transcriber track holds 12 MiB
        let document = " ".repeat(4 * 1024 * 1024);
        let objects = (0..3)
            .map(|group| crate::test_support::stored_object(group, 0, document.clone()))
            .collect();
        let (_, recording) = crate::test_support::stored_room(vec![
            (
                "anon/room/alice",
                vec![crate::test_support::recorded_audio_archive(0)],
            ),
            (
                "anon/room/bots/transcriber",
                vec![vec![(TRANSCRIPT_TRACK_NAME, objects)]],
            ),
        ])
        .await;

        // Act
        let records = records(&recording).await;

        // Assert
        assert!(records.unwrap().is_none());
    }
}
