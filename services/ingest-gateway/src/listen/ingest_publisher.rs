use anyhow::Result;
use broadcast::{Broadcast, BroadcastWriter, SourceTracks, VideoTrackInfo};
use mediapack::MediaEvent;

use crate::{
    listen::{
        renditions::RenditionFanout,
        stats_panel::{ConnectionRegistry, Registration},
    },
    relay_target::{RelaySession, RelayTarget},
};

#[derive(Clone)]
pub struct IngestOptions {
    /// `None` without `--moqt-url`: streams are demuxed and not published.
    pub relay: Option<RelayTarget>,
    pub transcode: bool,
    pub stats: Option<ConnectionRegistry>,
}

impl IngestOptions {
    /// A publisher of one stream into `namespace` on a relay session of its
    /// own, shown on the stats panel under `label`. `token`, carried by the
    /// stream, replaces `--auth-token`. Fails when the relay cannot be
    /// reached.
    pub async fn publisher(
        &self,
        label: String,
        token: Option<String>,
        namespace: Vec<String>,
    ) -> Result<IngestPublisher> {
        let relayed = match &self.relay {
            Some(target) => {
                let relay = target.connect(token).await?;
                let broadcast = Broadcast::new(&relay.session, namespace);
                Some(RelayedStream {
                    _registration: self
                        .stats
                        .as_ref()
                        .map(|registry| registry.register(label, &broadcast)),
                    writer: BroadcastWriter::run(broadcast, SourceTracks::default()),
                    renditions: None,
                    _relay: relay,
                })
            }
            None => None,
        };
        Ok(IngestPublisher {
            relayed,
            transcode: self.transcode,
        })
    }
}

pub struct IngestPublisher {
    relayed: Option<RelayedStream>,
    transcode: bool,
}

/// A stream's broadcast and the relay session it is published on.
struct RelayedStream {
    writer: BroadcastWriter,
    renditions: Option<RenditionFanout>,
    _registration: Option<Registration>,
    _relay: RelaySession,
}

impl IngestPublisher {
    pub fn push(&mut self, event: MediaEvent) -> Result<()> {
        let Some(stream) = &mut self.relayed else {
            return Ok(());
        };
        let rendition_sample = match &event {
            MediaEvent::VideoConfig(config) if self.transcode && stream.renditions.is_none() => {
                config.avc()?;
                let source = VideoTrackInfo::from_config(config, "Video".to_string())?;
                stream.renditions = RenditionFanout::run(&stream.writer, &source);
                None
            }
            MediaEvent::Video(sample) => Some(sample.clone()),
            _ => None,
        };
        // The writer numbers a keyframe's group, which the renditions look up,
        // so it gets the sample before the transcoder.
        stream.writer.push(event)?;
        if let (Some(renditions), Some(sample)) = (&stream.renditions, rendition_sample) {
            renditions.push(sample);
        }
        Ok(())
    }
}
