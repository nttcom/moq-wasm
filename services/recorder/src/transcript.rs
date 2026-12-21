use serde::{Deserialize, Serialize};

pub(crate) const TRANSCRIPT_FILE_NAME: &str = "transcript.json";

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
}
