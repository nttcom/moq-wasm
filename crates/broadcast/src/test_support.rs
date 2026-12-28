use std::{
    io,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use bytes::Bytes;
use mediapack::{
    MediaEvent, Timestamp, VideoConfig, VideoSample,
    mp4::{Demuxer, Fmp4TrackMuxer},
    vp8::Vp8Config,
};

use moqt::{
    CertificateVerification, ClientConfig, Endpoint, NATIVE, Session, SessionEvent, TrackName,
    TrackNamespace, TrackObject,
    publish::OriginalPublisher,
    server::{CertificateFiles, ServerConfig, write_self_signed_cert},
};
use tokio::sync::mpsc;

pub(crate) const TEST_TIMEOUT: Duration = Duration::from_secs(5);

mod fake_relay;

pub(crate) use fake_relay::FakeRelay;

use crate::{
    namespace_path::join_namespace,
    rendition_track::{RenditionConfig, RenditionKeyframes},
};

pub(crate) fn utf8_path(namespace: &TrackNamespace) -> String {
    join_namespace(&namespace.utf8_fields().expect("test namespaces are UTF-8"))
}

pub(crate) fn utf8_name(track_name: &TrackName) -> &str {
    track_name.to_str().expect("test track names are UTF-8")
}

pub(crate) async fn unwatched_broadcast(name: &str, namespace: &[&str]) -> crate::Broadcast {
    FakeRelay::spawn(name).broadcast(namespace).await
}

pub(crate) fn vp8_config() -> VideoConfig {
    VideoConfig::Vp8(Vp8Config {
        width: 64,
        height: 48,
    })
}

pub(crate) fn video_sample(dts_us: u64, is_keyframe: bool) -> VideoSample {
    VideoSample {
        data: Bytes::from_static(b"frame"),
        is_keyframe,
        pts: Timestamp::from_micros(dts_us),
        dts: Timestamp::from_micros(dts_us),
    }
}

pub(crate) fn keyframe_at(pts_us: u64) -> MediaEvent {
    MediaEvent::Video(video_sample(pts_us, true))
}

pub(crate) const VIDEO_TICK_US: u64 = 12;

pub(crate) fn decode_times(init_segment: &[u8], fragments: &[Bytes]) -> Vec<Timestamp> {
    let mut demuxer = Demuxer::new();
    let mut events = demuxer.push(init_segment).unwrap();
    for fragment in fragments {
        events.extend(demuxer.push(fragment).unwrap());
    }
    events.extend(demuxer.finish().unwrap());
    events
        .into_iter()
        .filter_map(|event| match event {
            MediaEvent::Video(sample) => Some(sample.dts),
            MediaEvent::Audio(sample) => Some(sample.pts),
            _ => None,
        })
        .collect()
}

/// Each fragment of a `vp8_config` CMAF video track as its group id and its
/// decode time in whole milliseconds after `capture_origin`, in track order.
pub(crate) fn cmaf_video_frames(
    mut fragments: Vec<TrackObject>,
    capture_origin: Timestamp,
) -> Vec<(u64, u64)> {
    fragments.sort_by_key(|fragment| (fragment.group_id, fragment.object_id));
    let init = Fmp4TrackMuxer::video(vp8_config()).init_segment().unwrap();
    let payloads: Vec<Bytes> = fragments
        .iter()
        .map(|fragment| fragment.payload.clone())
        .collect();
    fragments
        .iter()
        .zip(decode_times(&init, &payloads))
        .map(|(fragment, decoded)| {
            let after_origin_us = decoded.saturating_sub(capture_origin).micros();
            (fragment.group_id, (after_origin_us + 500) / 1000)
        })
        .collect()
}

pub(crate) fn rendition_config(keyframes: RenditionKeyframes) -> RenditionConfig {
    RenditionConfig {
        track: "video_low".to_string(),
        label: "Low".to_string(),
        bitrate: None,
        framerate: None,
        cmaf: false,
        keyframes,
    }
}

pub(crate) fn self_signed_server_config(name: &str) -> ServerConfig {
    self_signed_server_config_with_versions(name, vec![moqt::Version::Draft14])
}

fn self_signed_server_config_with_versions(
    name: &str,
    versions: Vec<moqt::Version>,
) -> ServerConfig {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("broadcast-test-{name}-{}", std::process::id()));
    let CertificateFiles {
        cert_path,
        key_path,
    } = write_self_signed_cert(&dir, &["localhost", "127.0.0.1"]).unwrap();
    ServerConfig {
        port: 0,
        cert_path,
        key_path,
        keep_alive_interval_sec: 5,
        versions,
        max_concurrent_bidi_streams: moqt::DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
        connection_receive_window: moqt::DEFAULT_CONNECTION_RECEIVE_WINDOW,
    }
}

static SECOND_DISPATCHER: LazyLock<tracing::Dispatch> =
    LazyLock::new(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));

pub(crate) struct CapturedLogs {
    buffer: Arc<Mutex<Vec<u8>>>,
}

impl CapturedLogs {
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.buffer.lock().unwrap()).into_owned()
    }
}

struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl io::Write for SharedWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the wrapper that keeps the second dispatcher"
)]
pub(crate) fn capture_logs(
    level: tracing::Level,
) -> (CapturedLogs, tracing::subscriber::DefaultGuard) {
    LazyLock::force(&SECOND_DISPATCHER);
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let logs = CapturedLogs {
        buffer: buffer.clone(),
    };
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(false)
        .with_writer(move || SharedWriter(buffer.clone()))
        .finish();
    (logs, tracing::subscriber::set_default(subscriber))
}

pub(crate) async fn connect(url: &str) -> Arc<Session> {
    let endpoint = Endpoint::<NATIVE>::create_client(&ClientConfig {
        certificate_verification: CertificateVerification::Disabled,
        ..ClientConfig::default()
    })
    .unwrap();
    Arc::new(endpoint.connect(url).await.unwrap().await.unwrap())
}

pub(crate) struct FakePublisher {
    pub(crate) url: String,
    pub(crate) origin: OriginalPublisher,
    served: mpsc::UnboundedReceiver<ReceivedSubscribe>,
}

pub(crate) struct ReceivedSubscribe {
    pub(crate) track_name: String,
    pub(crate) priority: u8,
    pub(crate) delivery_timeout_ms: Option<u64>,
}

impl FakePublisher {
    pub(crate) fn spawn(name: &str) -> Self {
        Self::spawn_with_versions(name, vec![moqt::Version::Draft14])
    }

    pub(crate) fn spawn_draft18(name: &str) -> Self {
        Self::spawn_with_versions(name, vec![moqt::Version::Draft18])
    }

    fn spawn_with_versions(name: &str, versions: Vec<moqt::Version>) -> Self {
        let endpoint = Endpoint::<NATIVE>::create_server(&self_signed_server_config_with_versions(
            name, versions,
        ))
        .unwrap();
        let url = format!("moqt://127.0.0.1:{}", endpoint.local_port().unwrap());
        let origin = OriginalPublisher::default();
        let (served_sender, served) = mpsc::unbounded_channel();
        let serving = origin.clone();
        tokio::spawn(async move {
            let handshake = endpoint.accept().await.unwrap().await.unwrap();
            let session = handshake.accept(&tracing::Span::current()).await.unwrap();
            while let Ok(event) = session.receive_event().await {
                let subscribed = match &event {
                    SessionEvent::Subscribe(handler) => Some(ReceivedSubscribe {
                        track_name: utf8_name(&handler.track_name).to_string(),
                        priority: handler.subscriber_priority,
                        delivery_timeout_ms: handler.delivery_timeout,
                    }),
                    _ => None,
                };
                serving.handle(event).await;
                if let Some(subscribe) = subscribed {
                    let _ = served_sender.send(subscribe);
                }
            }
        });
        Self {
            url,
            origin,
            served,
        }
    }

    pub(crate) async fn next_served(&mut self) -> String {
        self.next_subscribe().await.track_name
    }

    pub(crate) async fn next_subscribe(&mut self) -> ReceivedSubscribe {
        tokio::time::timeout(Duration::from_secs(5), self.served.recv())
            .await
            .expect("no track was subscribed")
            .expect("the publisher stopped serving")
    }
}
