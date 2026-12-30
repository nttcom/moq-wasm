//! Arrange steps and fixtures the tests share.

use std::{future::Future, sync::Arc};

use moq_wasm::test_support::{LocalRelay, TEST_TIMEOUT};

use crate::*;

pub(crate) async fn within<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(TEST_TIMEOUT, future)
        .await
        .expect("timed out")
}

pub(crate) async fn connect_to(relay: &LocalRelay) -> Arc<Session> {
    connect(
        relay.url().to_string(),
        ConnectOptions {
            token: None,
            certificate_verification: Some(CertificateVerification::Disabled),
        },
        None,
    )
    .await
    .unwrap()
}

pub(crate) fn namespace(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_string()).collect()
}

/// A publisher session that announced a broadcast in `room`.
pub(crate) async fn announce(
    relay: &LocalRelay,
    room: &[String],
) -> (Arc<Session>, Arc<LocalBroadcast>) {
    let publisher = connect_to(relay).await;
    let builder = publisher.create_broadcast(room.to_vec(), None).unwrap();
    let broadcast = within(builder.announce()).await.unwrap();
    (publisher, broadcast)
}

/// Waits until the source's video and audio tracks are both `wanted`.
pub(crate) async fn wait_for_demand(source: &MediaSource, wanted: bool) {
    let (mut video, mut audio) = (false, false);
    within(async {
        while !(video && audio) {
            let demand = source.demand_change().await.unwrap();
            match demand.track_name.as_str() {
                "video" => video = demand.wanted == wanted,
                "audio" => audio = demand.wanted == wanted,
                _ => {}
            }
        }
    })
    .await;
}

pub(crate) fn subscribe_options() -> SubscribeOptions {
    SubscribeOptions {
        filter: Some(SubscribeFilter::LargestObject),
        forward: true,
        priority: 128,
        delivery_timeout_ms: None,
    }
}

pub(crate) fn publish_options(retention_ms: u64) -> PublishTrackOptions {
    PublishTrackOptions {
        retention: Some(Retention::ForMs { ms: retention_ms }),
        publish: false,
        datagram: false,
        priority: 128,
        on_demand: false,
    }
}

pub(crate) fn vp8_keyframe() -> Vec<u8> {
    vec![0x00, 0x00, 0x00, 0x9d, 0x01, 0x2a, 64, 0, 48, 0]
}

pub(crate) fn source_options(audio: Option<&str>) -> MediaSourceOptions {
    MediaSourceOptions {
        video: "video".to_string(),
        audio: audio.map(str::to_string),
        label: "camera".to_string(),
        video_bitrate: None,
        video_framerate: None,
        on_demand: true,
        audio_delivery: Some(AudioDelivery::Subgroup),
    }
}

pub(crate) const H264_SPS: [u8; 24] = [
    0x67, 0x42, 0xd0, 0x0b, 0xda, 0x0a, 0x37, 0xe4, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00,
    0x00, 0x03, 0x00, 0x78, 0x3c, 0x48, 0x9a, 0x80,
];

pub(crate) const H264_PPS: [u8; 4] = [0x68, 0xce, 0x3c, 0x80];

pub(crate) const H264_IDR: [u8; 3] = [0x65, 0x88, 0x84];

pub(crate) const H264_NON_IDR: [u8; 3] = [0x41, 0x9a, 0x22];

pub(crate) fn h264_access_unit(nals: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    out
}

pub(crate) fn h264_keyframe() -> Vec<u8> {
    h264_access_unit(&[&H264_SPS, &H264_PPS, &H264_IDR])
}

pub(crate) fn h264_delta() -> Vec<u8> {
    h264_access_unit(&[&H264_NON_IDR])
}
