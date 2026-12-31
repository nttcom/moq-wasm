use anyhow::Context;
use serde::{Deserialize, Serialize};

/// `EventName` of the OTLP log record that carries a snapshot.
pub const EVENT_NAME: &str = "relay.stats.snapshot";
/// Attribute of that record holding the snapshot as JSON.
pub const EVENT_ATTRIBUTE: &str = "snapshot";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelaySnapshot {
    pub relay_id: String,
    pub timestamp_ms: u64,
    pub process: ProcessStats,
    pub sessions: Vec<SessionStats>,
    pub tracks: Vec<TrackStats>,
    pub subscriptions: Vec<SubscriptionStats>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessStats {
    pub rss_bytes: Option<u64>,
    pub cache_tracks: u64,
    pub cache_objects: u64,
    pub cache_payload_bytes: u64,
    /// Payload bytes in the relay's disk cache segments; 0 without one.
    #[serde(default)]
    pub disk_cache_bytes: u64,
    /// `RELAY_DISK_CACHE_BYTES`; 0 without a disk cache.
    #[serde(default)]
    pub disk_cache_max_bytes: u64,
    /// Sessions a drain waits for; excludes relay peers.
    #[serde(default)]
    pub client_sessions: u64,
    /// Unix milliseconds when the relay sent GOAWAY; `None` while it serves.
    pub draining_since_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionPeer {
    Client,
    Relay,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStats {
    pub session_id: u64,
    pub peer: SessionPeer,
    pub app_id: String,
    /// The negotiated draft, such as `draft-18`. `None` from an older relay.
    #[serde(default)]
    pub moqt_version: Option<String>,
    /// The peer's MOQT_IMPLEMENTATION, cut to 64 characters by the relay.
    /// `None` on a session the relay dialed, and from an older relay.
    #[serde(default)]
    pub implementation: Option<String>,
    pub remote_address: Option<String>,
    pub local_ip: Option<String>,
    pub dialed_relay_id: Option<String>,
    pub rtt_us: u64,
    pub current_mtu: u16,
    pub sent_bytes: u64,
    pub sent_packets: u64,
    pub lost_packets: u64,
    pub cwnd: u64,
    pub congestion_events: u64,
    pub sent_stream_data_blocked: u64,
    pub sent_data_blocked: u64,
    pub received_stop_sending: u64,
    pub received_bytes: u64,
    pub received_stream_data_blocked: u64,
    pub received_data_blocked: u64,
    pub received_reset_stream: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackStats {
    pub namespace: String,
    pub name: String,
    pub publisher_session_id: u64,
    pub bytes_received: u64,
    pub max_arrival_gap_since_last_snapshot_us: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionStats {
    pub namespace: String,
    pub name: String,
    pub publisher_session_id: u64,
    pub subscriber_session_id: u64,
    pub request_id: u64,
    pub bytes_sent: u64,
    pub streams_reset: u64,
    /// Datagrams dropped as larger than the subscriber's session allows
    /// (draft-14 §10.3, draft-18 §11.3).
    #[serde(default)]
    pub datagrams_dropped: u64,
    pub lag_behind_newest_received_us: u64,
}

impl RelaySnapshot {
    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a snapshot holds only serializable plain data")
    }

    pub fn from_json(bytes: &[u8]) -> anyhow::Result<Self> {
        serde_json::from_slice(bytes).context("payload is not a relay snapshot")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> RelaySnapshot {
        RelaySnapshot {
            relay_id: "relay-a".to_string(),
            timestamp_ms: 1_791_262_800_000,
            process: ProcessStats {
                rss_bytes: Some(123),
                cache_tracks: 1,
                cache_objects: 2,
                cache_payload_bytes: 3,
                disk_cache_bytes: 4,
                disk_cache_max_bytes: 6,
                client_sessions: 5,
                draining_since_ms: Some(1_791_262_799_000),
            },
            sessions: vec![SessionStats {
                session_id: 7,
                peer: SessionPeer::Client,
                app_id: "app".to_string(),
                moqt_version: Some("draft-18".to_string()),
                implementation: Some("moq-wasm-js/1.2.0".to_string()),
                remote_address: Some("192.0.2.1:50000".to_string()),
                local_ip: Some("192.0.2.2".to_string()),
                dialed_relay_id: Some("relay-b".to_string()),
                rtt_us: 12_000,
                current_mtu: 1452,
                sent_bytes: 1,
                sent_packets: 2,
                lost_packets: 3,
                cwnd: 5,
                congestion_events: 6,
                sent_stream_data_blocked: 7,
                sent_data_blocked: 8,
                received_stop_sending: 9,
                received_bytes: 10,
                received_stream_data_blocked: 11,
                received_data_blocked: 12,
                received_reset_stream: 13,
            }],
            tracks: vec![TrackStats {
                namespace: "app/live".to_string(),
                name: "video".to_string(),
                publisher_session_id: 7,
                bytes_received: 2,
                max_arrival_gap_since_last_snapshot_us: 4,
            }],
            subscriptions: vec![SubscriptionStats {
                namespace: "app/live".to_string(),
                name: "video".to_string(),
                publisher_session_id: 7,
                subscriber_session_id: 9,
                request_id: 2,
                bytes_sent: 2,
                streams_reset: 4,
                datagrams_dropped: 2,
                lag_behind_newest_received_us: 5,
            }],
        }
    }

    #[test]
    fn json_round_trip_keeps_every_field() {
        // Arrange
        let snapshot = snapshot();

        // Act
        let decoded = RelaySnapshot::from_json(&snapshot.to_json()).unwrap();

        // Assert
        assert_eq!(decoded, snapshot);
    }

    #[test]
    fn a_snapshot_without_disk_cache_bytes_decodes_as_zero() {
        // Arrange: a payload written before the field existed
        let json =
            r#"{"rss_bytes":null,"cache_tracks":1,"cache_objects":2,"cache_payload_bytes":3}"#;

        // Act
        let process: ProcessStats = serde_json::from_str(json).unwrap();

        // Assert
        assert_eq!(process.disk_cache_bytes, 0);
    }

    #[test]
    fn a_snapshot_from_a_relay_without_the_drain_fields_reads_as_serving() {
        // Arrange
        let mut json: serde_json::Value = serde_json::from_slice(&snapshot().to_json()).unwrap();
        let process = json["process"].as_object_mut().unwrap();
        process.remove("client_sessions");
        process.remove("draining_since_ms");

        // Act
        let decoded = RelaySnapshot::from_json(&serde_json::to_vec(&json).unwrap()).unwrap();

        // Assert
        assert_eq!(decoded.process.client_sessions, 0);
        assert_eq!(decoded.process.draining_since_ms, None);
    }

    #[test]
    fn a_session_from_a_relay_without_the_setup_fields_reads_as_unknown() {
        // Arrange
        let mut json: serde_json::Value = serde_json::from_slice(&snapshot().to_json()).unwrap();
        let session = json["sessions"][0].as_object_mut().unwrap();
        session.remove("moqt_version");
        session.remove("implementation");

        // Act
        let decoded = RelaySnapshot::from_json(&serde_json::to_vec(&json).unwrap()).unwrap();

        // Assert
        assert_eq!(decoded.sessions[0].moqt_version, None);
        assert_eq!(decoded.sessions[0].implementation, None);
    }

    #[test]
    fn peers_are_written_in_snake_case() {
        // Act
        let json = String::from_utf8(snapshot().to_json()).unwrap();

        // Assert
        assert!(json.contains(r#""peer":"client""#));
    }
}
