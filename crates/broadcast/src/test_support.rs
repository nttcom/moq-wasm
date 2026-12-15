use std::{path::PathBuf, sync::Arc, time::Duration};

use bytes::Bytes;
use mediapack::{MediaEvent, Timestamp, VideoConfig, VideoSample, mp4::Demuxer, vp8::Vp8Config};

use moqt::{
    CertificateVerification, ClientConfig, Endpoint, NATIVE, Session, SessionEvent, TrackName,
    TrackNamespace,
    publish::OriginalPublisher,
    server::{CertificateFiles, ServerConfig, write_self_signed_cert},
};
use tokio::sync::mpsc;

pub(crate) const TEST_TIMEOUT: Duration = Duration::from_secs(5);

mod fake_relay;

pub(crate) use fake_relay::FakeRelay;

use crate::namespace_path::join_namespace;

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
    MediaEvent::Video(VideoSample {
        data: Bytes::from_static(b"nal"),
        is_keyframe: true,
        pts: Timestamp::from_micros(pts_us),
        dts: Timestamp::from_micros(pts_us),
    })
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

pub(crate) fn self_signed_server_config(name: &str) -> ServerConfig {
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
        versions: vec![moqt::Version::Draft14],
    }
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
    served: mpsc::UnboundedReceiver<String>,
}

impl FakePublisher {
    pub(crate) fn spawn(name: &str) -> Self {
        let endpoint = Endpoint::<NATIVE>::create_server(&self_signed_server_config(name)).unwrap();
        let url = format!("moqt://127.0.0.1:{}", endpoint.local_port().unwrap());
        let origin = OriginalPublisher::default();
        let (served_sender, served) = mpsc::unbounded_channel();
        let serving = origin.clone();
        tokio::spawn(async move {
            let handshake = endpoint.accept().await.unwrap().await.unwrap();
            let session = handshake.accept(&tracing::Span::current()).await.unwrap();
            while let Ok(event) = session.receive_event().await {
                let subscribed = match &event {
                    SessionEvent::Subscribe(handler) => {
                        Some(utf8_name(&handler.track_name).to_string())
                    }
                    _ => None,
                };
                serving.handle(event).await;
                if let Some(track_name) = subscribed {
                    let _ = served_sender.send(track_name);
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
        tokio::time::timeout(Duration::from_secs(5), self.served.recv())
            .await
            .expect("no track was subscribed")
            .expect("the publisher stopped serving")
    }
}
