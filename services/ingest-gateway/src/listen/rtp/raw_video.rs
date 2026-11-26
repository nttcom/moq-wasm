use anyhow::{Context, Result};
use broadcast::{
    Broadcast, BroadcastWriter, RenditionConfig, RenditionKeyframes, RenditionTrack, SourceTracks,
};
use bytes::Bytes;
use mediapack::{
    MediaEvent, StreamSet, VideoConfig,
    htj2k::{Htj2kConfig, Htj2kSampling},
    raw_video::RawVideoFrame,
    rtp::{Codec, MediaDescription, RawVideoDepacketizer, SessionDescription},
};
use tokio::{
    sync::mpsc,
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use transcode::htj2k::{EncodePipeline, EncodedFrame, PROXY_SCALE};

use crate::listen::{
    ingest_publisher::IngestOptions,
    rtp::{IDLE_TIMEOUT, bind, receive_task::receive_datagrams},
};

/// A 1080p 4:2:2 frame is 4 MB and arrives as one burst, so the socket
/// buffer holds several of them. macOS caps it at `kern.ipc.maxsockbuf` and
/// Linux at `net.core.rmem_max`.
const UDP_RECEIVE_BUFFER: usize = 32 * 1024 * 1024;
/// About a third of a second of 1080p30 in 1400-byte packets.
const CHANNEL_CAPACITY: usize = 32 * 1024;
const FULL_TRACK_NAME: &str = "full";
const PROXY_TRACK_NAME: &str = "proxy";

/// Publishes each uncompressed video stream of the session as a broadcast of
/// its own, `<namespace>/cam<N>` for the `N`th raw video section, with a
/// full-size HTJ2K track and a proxy track at a quarter of its size.
pub(super) async fn run_raw_video_session(
    description: SessionDescription,
    namespace: Vec<String>,
    options: IngestOptions,
) -> Result<()> {
    let mut cameras = JoinSet::new();
    for (index, media) in description
        .media
        .iter()
        .filter(|media| matches!(media.codec, Codec::RawVideo(_)))
        .enumerate()
    {
        let camera = CameraIngestTask::run(
            &description,
            media,
            [namespace.clone(), vec![format!("cam{}", index + 1)]].concat(),
            options.clone(),
        )
        .await?;
        cameras.spawn(camera.finished());
    }
    while cameras.join_next().await.is_some() {}
    Ok(())
}

/// Receives one raw video section and publishes it, one broadcast per run of
/// datagrams: `IDLE_TIMEOUT` without one ends the broadcast, and the next
/// datagram starts another.
struct CameraIngestTask {
    handle: JoinHandle<()>,
}

impl CameraIngestTask {
    async fn run(
        description: &SessionDescription,
        media: &MediaDescription,
        namespace: Vec<String>,
        options: IngestOptions,
    ) -> Result<Self> {
        RawVideoDepacketizer::new(media)?;
        let socket = bind(
            media.port,
            description.destination_of(media),
            UDP_RECEIVE_BUFFER,
        )
        .await
        .context("raise kern.ipc.maxsockbuf (macOS) or net.core.rmem_max (Linux)")?;
        let (packet_sender, mut packet_receiver) = mpsc::channel(CHANNEL_CAPACITY);
        let receiver = tokio::spawn(receive_datagrams(socket, packet_sender));
        let media = media.clone();
        tracing::info!(port = media.port, track_namespace = %namespace.join("/"), "raw video RTP listener started");
        let handle = tokio::spawn(async move {
            while let Some(first) = packet_receiver.recv().await {
                let label = namespace.join("/");
                tracing::info!(track_namespace = %label, "raw video stream started");
                if let Err(error) = publish(
                    first,
                    &media,
                    &mut packet_receiver,
                    &options,
                    namespace.clone(),
                )
                .await
                {
                    tracing::warn!(track_namespace = %label, ?error, "raw video stream failed");
                }
            }
            receiver.abort();
        });
        Ok(Self { handle })
    }

    async fn finished(self) {
        let _ = self.handle.await;
    }
}

async fn publish(
    first: Bytes,
    media: &MediaDescription,
    packet_receiver: &mut mpsc::Receiver<Bytes>,
    options: &IngestOptions,
    namespace: Vec<String>,
) -> Result<()> {
    let label = namespace.join("/");
    let mut depacketizer = RawVideoDepacketizer::new(media)?;
    let format = depacketizer.format();
    let (connection, _registration) = options.connect(format!("rtp raw {label}"));
    let mut writer = BroadcastWriter::run(
        Broadcast::new(connection, namespace),
        SourceTracks {
            video: FULL_TRACK_NAME.to_string(),
            video_label: format!("Full {}x{}", format.width, format.height),
            audio: format!("{FULL_TRACK_NAME}_audio"),
            audio_label: "Audio".to_string(),
            cmaf: false,
            switching_set: FULL_TRACK_NAME.to_string(),
            ..SourceTracks::default()
        },
    );
    let mut proxy_track = RenditionTrack::new(
        &writer,
        RenditionConfig {
            track: PROXY_TRACK_NAME.to_string(),
            label: format!(
                "Proxy {}x{}",
                format.width / PROXY_SCALE,
                format.height / PROXY_SCALE
            ),
            bitrate: None,
            framerate: None,
            cmaf: false,
            keyframes: RenditionKeyframes::SameFrames,
        },
    );
    let config = |width, height| {
        MediaEvent::VideoConfig(VideoConfig::Htj2k(Htj2kConfig {
            width,
            height,
            sampling: Htj2kSampling::YCbCr422,
        }))
    };
    writer.push(MediaEvent::Streams(StreamSet {
        has_video: true,
        has_audio: false,
    }))?;
    writer.push(config(format.width, format.height))?;
    proxy_track
        .push(config(
            format.width / PROXY_SCALE,
            format.height / PROXY_SCALE,
        ))
        .await?;

    let mut pipeline = EncodePipeline::run(format)?;
    let mut stats = StreamStats::default();
    stats.depacketize(&mut depacketizer, &mut pipeline, &first)?;
    loop {
        tokio::select! {
            datagram = timeout(IDLE_TIMEOUT, packet_receiver.recv()) => {
                let Ok(Some(datagram)) = datagram else { break };
                stats.depacketize(&mut depacketizer, &mut pipeline, &datagram)?;
            }
            Some(encoded) = pipeline.next() => {
                write(&mut writer, &mut proxy_track, encoded?).await?;
                stats.published += 1;
            }
        }
    }
    for frame in depacketizer.finish()? {
        stats.queue(&mut pipeline, frame);
    }
    while stats.published < stats.queued {
        let Some(encoded) = pipeline.next().await else {
            break;
        };
        write(&mut writer, &mut proxy_track, encoded?).await?;
        stats.published += 1;
    }
    tracing::info!(
        track_namespace = %label,
        frames = stats.published,
        frames_lost = depacketizer.dropped_frames(),
        frames_dropped = stats.dropped,
        "raw video stream ended"
    );
    Ok(())
}

async fn write(
    writer: &mut BroadcastWriter,
    proxy_track: &mut RenditionTrack,
    encoded: EncodedFrame,
) -> Result<()> {
    writer.push(MediaEvent::Video(encoded.full))?;
    proxy_track.push(MediaEvent::Video(encoded.proxy)).await
}

#[derive(Default)]
struct StreamStats {
    queued: u64,
    published: u64,
    dropped: u64,
}

impl StreamStats {
    fn depacketize(
        &mut self,
        depacketizer: &mut RawVideoDepacketizer,
        pipeline: &mut EncodePipeline,
        datagram: &[u8],
    ) -> Result<()> {
        for frame in depacketizer.push(datagram)? {
            self.queue(pipeline, frame);
        }
        Ok(())
    }

    fn queue(&mut self, pipeline: &mut EncodePipeline, frame: RawVideoFrame) {
        if pipeline.push(frame) {
            self.queued += 1;
        } else {
            self.dropped += 1;
            tracing::warn!("HTJ2K encoders are behind; dropping a raw video frame");
        }
    }
}
