use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    recording::Layout,
    transcribe::{LANGUAGE_ERROR, valid_language},
};

fn default_transcribe_language() -> String {
    "ja".to_string()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RecordingFormat {
    #[default]
    Mp4,
    Moq,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordingOptions {
    pub(crate) layout: Layout,
    pub(crate) composite: bool,
    pub(crate) format: RecordingFormat,
    pub(crate) transcribe: Option<String>,
    pub(crate) transcribe_language: String,
}

impl RecordingOptions {
    pub(crate) fn from_json(body: &Value) -> Result<Self, String> {
        let layout = match body.get("layout").and_then(Value::as_str) {
            None => Layout::Combined,
            Some(name) => Layout::from_str(name, false)
                .map_err(|_| "layout must be combined or per-track".to_string())?,
        };
        let composite = match body.get("composite") {
            None => false,
            Some(Value::Bool(composite)) => *composite,
            Some(_) => return Err("composite must be a boolean".to_string()),
        };
        let format = match body.get("format") {
            None => RecordingFormat::Mp4,
            Some(Value::String(name)) => RecordingFormat::from_str(name, false)
                .map_err(|_| "format must be mp4 or moq".to_string())?,
            Some(_) => return Err("format must be mp4 or moq".to_string()),
        };
        let transcribe = match body.get("transcribe") {
            None => None,
            Some(Value::String(name)) if name == "cohere-transcribe-2" => Some(name.clone()),
            Some(_) => return Err("transcribe must be cohere-transcribe-2".to_string()),
        };
        let transcribe_language = match body.get("transcribe_language") {
            None => default_transcribe_language(),
            Some(Value::String(language)) if valid_language(language) => language.clone(),
            Some(_) => return Err(format!("transcribe_language {LANGUAGE_ERROR}")),
        };
        Ok(Self {
            layout,
            composite,
            format,
            transcribe,
            transcribe_language,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct StateFields {
    state: String,
    error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(into = "StateFields", try_from = "StateFields")]
pub(crate) enum RoomState {
    Starting,
    Recording,
    Stopping,
    Finished,
    Failed(String),
}

impl RoomState {
    pub(crate) fn is_active(&self) -> bool {
        matches!(self, Self::Starting | Self::Recording | Self::Stopping)
    }
}

impl From<RoomState> for StateFields {
    fn from(state: RoomState) -> Self {
        let (state, error) = match state {
            RoomState::Starting => ("starting", None),
            RoomState::Recording => ("recording", None),
            RoomState::Stopping => ("stopping", None),
            RoomState::Finished => ("finished", None),
            RoomState::Failed(error) => ("failed", Some(error)),
        };
        Self {
            state: state.to_string(),
            error,
        }
    }
}

impl TryFrom<StateFields> for RoomState {
    type Error = String;

    fn try_from(fields: StateFields) -> Result<Self, String> {
        Ok(match fields.state.as_str() {
            "starting" => Self::Starting,
            "recording" => Self::Recording,
            "stopping" => Self::Stopping,
            "finished" => Self::Finished,
            "failed" => Self::Failed(fields.error.unwrap_or_default()),
            other => return Err(format!("unknown recording state {other}")),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct MemberStatus {
    pub(crate) namespace: String,
    pub(crate) started_at_ms: u64,
    #[serde(default)]
    pub(crate) finished: bool,
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(into = "StateFields", try_from = "StateFields")]
pub(crate) enum JobState {
    Waiting,
    Running,
    Done,
    Skipped(String),
    Failed(String),
}

impl From<JobState> for StateFields {
    fn from(state: JobState) -> Self {
        let (state, error) = match state {
            JobState::Waiting => ("waiting", None),
            JobState::Running => ("running", None),
            JobState::Done => ("done", None),
            JobState::Skipped(reason) => ("skipped", Some(reason)),
            JobState::Failed(error) => ("failed", Some(error)),
        };
        Self {
            state: state.to_string(),
            error,
        }
    }
}

impl TryFrom<StateFields> for JobState {
    type Error = String;

    fn try_from(fields: StateFields) -> Result<Self, String> {
        let error = fields.error.unwrap_or_default();
        Ok(match fields.state.as_str() {
            "waiting" => Self::Waiting,
            "running" | "composing" => Self::Running,
            "done" => Self::Done,
            "skipped" => Self::Skipped(error),
            "failed" => Self::Failed(error),
            other => return Err(format!("unknown job state {other}")),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RoomRecord {
    pub(crate) id: String,
    pub(crate) namespace_prefix: String,
    pub(crate) layout: Layout,
    #[serde(default)]
    pub(crate) format: RecordingFormat,
    #[serde(default)]
    pub(crate) composite: bool,
    /// Speech recognition model the recording is transcribed with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) transcribe: Option<String>,
    #[serde(default = "default_transcribe_language")]
    pub(crate) transcribe_language: String,
    #[serde(flatten)]
    pub(crate) state: RoomState,
    #[serde(default)]
    pub(crate) members: Vec<MemberStatus>,
    #[serde(default)]
    pub(crate) updated_at_ms: u64,
}

#[cfg(test)]
mod tests {
    use serde_json::{from_value, json, to_value};

    use super::*;

    #[test]
    fn recording_options_default_to_a_combined_mp4_without_composite() {
        // Act
        let defaults = RecordingOptions::from_json(&json!({})).unwrap();
        let invalid = RecordingOptions::from_json(&json!({ "format": "webm" }));

        // Assert
        assert_eq!(
            defaults,
            RecordingOptions {
                layout: Layout::Combined,
                composite: false,
                format: RecordingFormat::Mp4,
                transcribe: None,
                transcribe_language: "ja".to_string(),
            }
        );
        assert_eq!(invalid, Err("format must be mp4 or moq".to_string()));
    }

    #[test]
    fn transcription_accepts_only_cohere_transcribe_2() {
        // Act
        let accepted = RecordingOptions::from_json(&json!({ "transcribe": "cohere-transcribe-2" }));
        let wrong_model = RecordingOptions::from_json(&json!({ "transcribe": "whisper" }));
        let wrong_type = RecordingOptions::from_json(&json!({ "transcribe": true }));

        // Assert
        assert_eq!(
            accepted.unwrap(),
            RecordingOptions {
                layout: Layout::Combined,
                composite: false,
                format: RecordingFormat::Mp4,
                transcribe: Some("cohere-transcribe-2".to_string()),
                transcribe_language: "ja".to_string(),
            }
        );
        assert_eq!(
            wrong_model,
            Err("transcribe must be cohere-transcribe-2".to_string())
        );
        assert_eq!(
            wrong_type,
            Err("transcribe must be cohere-transcribe-2".to_string())
        );
    }

    #[test]
    fn transcription_language_accepts_two_lowercase_letters() {
        // Act
        let english = RecordingOptions::from_json(&json!({
            "transcribe": "cohere-transcribe-2",
            "transcribe_language": "en",
        }));
        let invalid = [
            json!({ "transcribe_language": "EN" }),
            json!({ "transcribe_language": "fil" }),
            json!({ "transcribe_language": "e" }),
            json!({ "transcribe_language": "engl" }),
            json!({ "transcribe_language": "ja-JP" }),
            json!({ "transcribe_language": "12" }),
            json!({ "transcribe_language": true }),
        ];

        // Assert
        assert_eq!(english.unwrap().transcribe_language, "en".to_string());
        for body in invalid {
            assert_eq!(
                RecordingOptions::from_json(&body),
                Err(format!("transcribe_language {LANGUAGE_ERROR}"))
            );
        }
    }

    #[test]
    fn a_record_reads_back_what_it_wrote() {
        // Arrange
        let record = RoomRecord {
            id: "1700000000000-a1b2c3".to_string(),
            namespace_prefix: "anon/research".to_string(),
            layout: Layout::PerTrack,
            format: RecordingFormat::Mp4,
            composite: true,
            transcribe: Some("cohere-transcribe-2".to_string()),
            transcribe_language: "en".to_string(),
            state: RoomState::Failed("relay gone".to_string()),
            members: vec![MemberStatus {
                namespace: "anon/research/ucchy".to_string(),
                started_at_ms: 1_700_000_000_100,
                finished: true,
                error: None,
            }],
            updated_at_ms: 1_700_000_030_000,
        };

        // Act
        let read: RoomRecord = from_value(to_value(&record).unwrap()).unwrap();

        // Assert
        assert_eq!(read, record);
        let mut legacy = to_value(&record).unwrap();
        legacy.as_object_mut().unwrap().remove("format");
        assert_eq!(
            from_value::<RoomRecord>(legacy.clone()).unwrap().format,
            RecordingFormat::Mp4
        );
        legacy["format"] = json!(17);
        assert!(from_value::<RoomRecord>(legacy).is_err());
    }

    #[test]
    fn a_record_and_a_job_state_keep_their_json_shape() {
        // Arrange
        let record = RoomRecord {
            id: "1700000000000-a1b2c3".to_string(),
            namespace_prefix: "anon/research".to_string(),
            layout: Layout::Combined,
            format: RecordingFormat::Moq,
            composite: false,
            transcribe: None,
            transcribe_language: "ja".to_string(),
            state: RoomState::Recording,
            members: vec![MemberStatus {
                namespace: "anon/research/ucchy".to_string(),
                started_at_ms: 1_700_000_000_100,
                finished: false,
                error: None,
            }],
            updated_at_ms: 1_700_000_030_000,
        };

        // Act
        let record_json = to_value(&record).unwrap().to_string();
        let waiting = to_value(JobState::Waiting).unwrap().to_string();
        let skipped = to_value(JobState::Skipped("no media".to_string()))
            .unwrap()
            .to_string();

        // Assert
        assert_eq!(
            record_json,
            concat!(
                r#"{"composite":false,"error":null,"format":"moq","id":"1700000000000-a1b2c3","#,
                r#""layout":"combined","members":[{"error":null,"finished":false,"#,
                r#""namespace":"anon/research/ucchy","started_at_ms":1700000000100}],"#,
                r#""namespace_prefix":"anon/research","state":"recording","#,
                r#""transcribe_language":"ja","updated_at_ms":1700000030000}"#,
            )
        );
        assert_eq!(waiting, r#"{"error":null,"state":"waiting"}"#);
        assert_eq!(skipped, r#"{"error":"no media","state":"skipped"}"#);
        assert_eq!(
            to_value(JobState::Running).unwrap().to_string(),
            r#"{"error":null,"state":"running"}"#
        );
        assert_eq!(
            from_value::<JobState>(json!({ "state": "composing" })).unwrap(),
            JobState::Running
        );
    }

    #[test]
    fn reads_a_record_with_only_its_required_fields() {
        // Arrange
        let record = json!({
            "id": "1700000000000-a1b2c3",
            "namespace_prefix": "anon/research",
            "layout": "per-track",
            "state": "failed",
            "members": [{ "namespace": "anon/research/ucchy", "started_at_ms": 1 }],
        });
        let job_state = json!({ "state": "failed" });

        // Act
        let record: RoomRecord = from_value(record).unwrap();
        let job_state: JobState = from_value(job_state).unwrap();

        // Assert
        assert_eq!(
            record,
            RoomRecord {
                id: "1700000000000-a1b2c3".to_string(),
                namespace_prefix: "anon/research".to_string(),
                layout: Layout::PerTrack,
                format: RecordingFormat::Mp4,
                composite: false,
                transcribe: None,
                transcribe_language: "ja".to_string(),
                state: RoomState::Failed(String::new()),
                members: vec![MemberStatus {
                    namespace: "anon/research/ucchy".to_string(),
                    started_at_ms: 1,
                    finished: false,
                    error: None,
                }],
                updated_at_ms: 0,
            }
        );
        assert_eq!(job_state, JobState::Failed(String::new()));
        assert!(from_value::<JobState>(json!({ "state": "lost" })).is_err());
    }
}
