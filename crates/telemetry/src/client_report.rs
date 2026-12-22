//! The body clients post to the observability server's `/api/client-telemetry`.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

/// The observability server rejects a report carrying more logs, stats,
/// publisher stats or spans than this, each kind counted separately.
pub const MAX_RECORDS: usize = 100;

/// Unknown keys are ignored.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientReport {
    pub token: Option<String>,
    #[serde(default)]
    pub service: ClientService,
    pub client_id: String,
    pub page: String,
    #[serde(default)]
    pub logs: Vec<ClientLog>,
    #[serde(default)]
    pub stats: Vec<PlayerStats>,
    #[serde(default)]
    pub publisher_stats: Vec<PublisherStats>,
    #[serde(default)]
    pub spans: Vec<ClientSpan>,
}

/// The kind of client, which becomes `service.name`. A fixed set, so a client
/// cannot pose as a server's service.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClientService {
    #[default]
    Browser,
    MoqCli,
    Python,
    Rust,
}

impl ClientService {
    pub fn name(self) -> &'static str {
        match self {
            Self::Browser => "browser",
            Self::MoqCli => "moq-cli",
            Self::Python => "python",
            Self::Rust => "rust",
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientLog {
    pub time_ms: u64,
    pub level: String,
    pub target: String,
    pub message: String,
    #[serde(default)]
    pub fields: Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
}

impl ClientLog {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("a log holds only plain JSON data")
    }
}

/// A closed `tracing` span. Ids are lowercase hex, as OTLP/JSON carries them.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientSpan {
    pub trace_id: String,
    pub span_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    pub name: String,
    pub start_time_ms: u64,
    pub end_time_ms: u64,
    #[serde(default)]
    pub fields: Map<String, Value>,
}

impl ClientSpan {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("a span holds only plain JSON data")
    }
}

/// One sample of a player's `stats()`. `trackNamespace` and `mediaSource` are
/// absent when the page plays a single track.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerStats {
    pub time_ms: u64,
    pub track_namespace: Option<String>,
    pub media_source: Option<String>,
    pub values: PlayerStatValues,
}

/// One sample of a player's statistics; a `None` field produces no point.
/// Unless noted, values are gauges.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerStatValues {
    /// Milliseconds from capture to presentation.
    pub viewer_delay_ms: Option<f64>,
    /// Buffered playout delay, in milliseconds.
    pub buffer_ms: Option<f64>,
    /// Receive rate in kbit/s per media kind.
    /// A value of another shape, such as the number moq-wasm 0.7.0 and earlier
    /// send, is read as empty instead of rejecting the report.
    #[serde(default, deserialize_with = "per_media_kind_or_default")]
    pub received_kbps: PerMediaKind,
    /// Audio playback discontinuities since playback started.
    pub audio_breaks: Option<f64>,
    /// Milliseconds of audio concealed since playback started.
    pub audio_concealed_ms: Option<f64>,
    /// Milliseconds shed from playout since playback started.
    pub shed_ms: Option<f64>,
    /// Spread of arrival times, in milliseconds.
    pub arrival_spread_ms: Option<f64>,
    /// Audio-video sync offset in milliseconds; positive when video leads audio.
    pub sync_offset_ms: Option<f64>,
    /// Video frames never shown since playback started.
    pub video_dropped_frames: Option<f64>,
    /// Video frames shown more than a frame period late since playback started.
    pub video_late_frames: Option<f64>,
    /// Longest wait between two objects of a kind within the last 10 s, in milliseconds.
    #[serde(default)]
    pub max_arrival_gap_ms: PerMediaKind,
    /// Median capture-to-arrival delay of a kind within the last 10 s, in milliseconds.
    #[serde(default)]
    pub arrival_delay_ms: PerMediaKind,
}

/// One sample of a published source's `stats()`. `mediaSource` is the
/// source's name, which is the name of its video track.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublisherStats {
    pub time_ms: u64,
    pub track_namespace: Option<String>,
    pub media_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<AudioPublisherStatValues>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<VideoPublisherStatValues>,
}

/// One sample of an audio publisher's statistics over the trailing second;
/// a `None` field produces no point. All values are gauges.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioPublisherStatValues {
    /// Encoded audio bitrate in kbit/s.
    pub encoded_kbps: Option<f64>,
    #[serde(default)]
    pub input: AudioInputStatValues,
}

/// What the audio track gave the encoder over the trailing second; a `None`
/// field produces no point. All values are gauges.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioInputStatValues {
    /// Input frames per second.
    pub frames_per_second: Option<f64>,
    /// Sample rate of the latest input frame, in Hz.
    pub sample_rate: Option<f64>,
    /// Channel count of the latest input frame.
    pub number_of_channels: Option<f64>,
    /// Quietest input level in dBov; 0 is loudest and -127 is silence.
    pub min_level_dbov: Option<f64>,
    /// Level of the mean input power in dBov; 0 is loudest and -127 is silence.
    pub mean_level_dbov: Option<f64>,
}

/// One sample of a video publisher's statistics over the trailing second; a
/// `None` field produces no point. Rates are gauges and counts are cumulative
/// since the source was published.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoPublisherStatValues {
    #[serde(flatten)]
    pub encoded: EncodedVideoStatValues,
    /// Frames the encoder dropped since the source was published.
    pub dropped_frames: Option<f64>,
    /// Encoder failures since the source was published.
    pub encoder_errors: Option<f64>,
    /// By rendition name.
    #[serde(default)]
    pub renditions: BTreeMap<String, EncodedVideoStatValues>,
}

/// What one video encoder output over the trailing second; a `None` field
/// produces no point. All values are gauges.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncodedVideoStatValues {
    /// Encoded video bitrate in kbit/s.
    pub encoded_kbps: Option<f64>,
    /// Encoded video frames per second.
    pub encoded_frames_per_second: Option<f64>,
    /// Coded size of the latest decoder configuration the encoder output.
    pub frame_size: Option<FrameSize>,
}

/// Coded size of a video encoder's latest decoder configuration.
#[derive(Debug, Serialize, Deserialize)]
pub struct FrameSize {
    pub width: f64,
    pub height: f64,
}

/// A value per media kind; `None` produces no point for that kind.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PerMediaKind {
    pub video: Option<f64>,
    pub audio: Option<f64>,
}

fn per_media_kind_or_default<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<PerMediaKind, D::Error> {
    let value = Value::deserialize(deserializer)?;
    Ok(PerMediaKind::deserialize(value).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{ClientLog, ClientSpan, PlayerStatValues};

    #[test]
    fn a_log_and_a_span_without_ids_leave_them_out() {
        // Arrange
        let log = ClientLog {
            time_ms: 1,
            level: "info".into(),
            target: "moqt".into(),
            message: "m".into(),
            fields: Default::default(),
            trace_id: None,
            span_id: None,
        };
        let span = ClientSpan {
            trace_id: "t".into(),
            span_id: "s".into(),
            parent_span_id: None,
            name: "n".into(),
            start_time_ms: 1,
            end_time_ms: 2,
            fields: Default::default(),
        };

        // Act
        let log = serde_json::to_value(&log).unwrap();
        let span = serde_json::to_value(&span).unwrap();

        // Assert
        assert_eq!(
            log,
            json!({ "timeMs": 1, "level": "info", "target": "moqt", "message": "m", "fields": {} })
        );
        assert_eq!(
            span,
            json!({ "traceId": "t", "spanId": "s", "name": "n", "startTimeMs": 1, "endTimeMs": 2, "fields": {} })
        );
    }

    #[test]
    fn a_received_bitrate_of_another_shape_is_left_out_instead_of_failing() {
        // Arrange
        let values = json!({ "bufferMs": 120, "receivedKbps": 1500 });

        // Act
        let values: PlayerStatValues = serde_json::from_value(values).unwrap();

        // Assert
        assert_eq!(values.buffer_ms, Some(120.0));
        assert_eq!(values.received_kbps.video, None);
        assert_eq!(values.received_kbps.audio, None);
    }
}
