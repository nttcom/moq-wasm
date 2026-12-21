use std::sync::{Arc, OnceLock};

use mediapack::{
    AudioConfig, MediaEvent, Timestamp,
    loc::{self, LocObject},
};
use moqt::{
    TrackReader,
    client::ReceivedObject,
    executor::{self, AbortOnDrop},
};
use secure_objects::FullTrackName;
use tokio::sync::mpsc;

use crate::e2ee::{NamespaceKeys, unprotect_received_object};

pub(super) enum TrackKind {
    Video(loc::VideoCodec),
    Audio(AudioConfig),
}

pub(super) struct TrackEncryption {
    pub(super) keys: NamespaceKeys,
    pub(super) track: FullTrackName,
}

pub(super) struct StartPoint {
    has_video: bool,
    capture_origin: OnceLock<Timestamp>,
}

impl StartPoint {
    pub(super) fn new(has_video: bool) -> Self {
        Self {
            has_video,
            capture_origin: OnceLock::new(),
        }
    }

    pub(super) fn capture_origin(&self) -> Option<Timestamp> {
        self.capture_origin.get().copied()
    }

    fn admits(&self, kind: &TrackKind, object: &LocObject) -> bool {
        let capture = object.capture_timestamp();
        if matches!(kind, TrackKind::Video(_)) || !self.has_video {
            self.capture_origin
                .get_or_init(|| capture.unwrap_or(Timestamp::ZERO));
            return true;
        }
        self.capture_origin
            .get()
            .is_some_and(|origin| capture.is_none_or(|capture| capture >= *origin))
    }
}

pub(super) struct TrackReceiveTask {
    _handle: AbortOnDrop,
}

impl TrackReceiveTask {
    pub(super) fn run(
        name: String,
        reader: TrackReader,
        kind: TrackKind,
        start: Arc<StartPoint>,
        media_sender: mpsc::Sender<MediaEvent>,
        encryption: Option<TrackEncryption>,
    ) -> Self {
        let handle = executor::spawn(
            "broadcast-track-receive",
            receive_track(name, reader, kind, start, media_sender, encryption),
        )
        .abort_on_drop();
        Self { _handle: handle }
    }
}

async fn receive_track(
    name: String,
    mut reader: TrackReader,
    kind: TrackKind,
    start: Arc<StartPoint>,
    media_sender: mpsc::Sender<MediaEvent>,
    encryption: Option<TrackEncryption>,
) {
    let mut demuxer = None;
    loop {
        let object = match reader.next_object().await {
            Ok(Some(object)) => object,
            Ok(None) => {
                tracing::info!(track = %name, "track ended");
                break;
            }
            Err(error) => {
                tracing::warn!(track = %name, %error, "track is malformed");
                break;
            }
        };
        let (extension_headers, payload) = match &encryption {
            Some(encryption) => {
                let received = ReceivedObject::from(object);
                match unprotect_received_object(&encryption.track, &encryption.keys, received) {
                    Ok(object) => (object.extension_headers, object.payload),
                    Err(_) => continue,
                }
            }
            None => (object.extension_headers, object.payload),
        };
        let object = LocObject {
            extensions: loc::from_extension_headers(&extension_headers),
            payload,
        };
        if !start.admits(&kind, &object) {
            continue;
        }
        let demuxer = demuxer.get_or_insert_with(|| {
            let origin = start
                .capture_origin()
                .expect("an admitted object sets the capture origin");
            match &kind {
                TrackKind::Video(codec) => loc::Demuxer::video(*codec),
                TrackKind::Audio(config) => loc::Demuxer::audio(config.clone()),
            }
            .with_capture_origin(origin)
        });
        let events = match demuxer.push(&object) {
            Ok(events) => events,
            Err(error) => {
                tracing::warn!(track = %name, %error, "object dropped");
                continue;
            }
        };
        for event in events {
            if matches!(event, MediaEvent::Streams(_)) {
                continue;
            }
            if media_sender.send(event).await.is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;

    fn audio() -> TrackKind {
        TrackKind::Audio(AudioConfig::Pcma {
            sample_rate: 8_000,
            channels: 1,
        })
    }

    fn object(capture_micros: Option<u64>) -> LocObject {
        LocObject {
            extensions: capture_micros
                .map(|micros| loc::LocExtension::varint(loc::TIMESTAMP_ID, micros))
                .into_iter()
                .collect(),
            payload: Bytes::new(),
        }
    }

    #[test]
    fn holds_audio_to_the_capture_time_the_video_starts_at() {
        // Arrange
        let start = StartPoint::new(true);

        // Act
        let before_video = start.admits(&audio(), &object(Some(900)));
        let video = start.admits(
            &TrackKind::Video(loc::VideoCodec::H264),
            &object(Some(1_000)),
        );
        let captured_earlier = start.admits(&audio(), &object(Some(999)));
        let captured_with_video = start.admits(&audio(), &object(Some(1_000)));
        let unstamped = start.admits(&audio(), &object(None));

        // Assert
        assert_eq!(
            [
                before_video,
                video,
                captured_earlier,
                captured_with_video,
                unstamped
            ],
            [false, true, false, true, true]
        );
        assert_eq!(start.capture_origin(), Some(Timestamp::from_micros(1_000)));
    }

    #[test]
    fn passes_audio_of_a_broadcast_without_video() {
        // Arrange
        let start = StartPoint::new(false);

        // Act
        let first = start.admits(&audio(), &object(Some(3_000)));
        let earlier = start.admits(&audio(), &object(Some(2_000)));

        // Assert
        assert!(first && earlier);
        assert_eq!(start.capture_origin(), Some(Timestamp::from_micros(3_000)));
    }
}
