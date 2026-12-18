use anyhow::Result;
use broadcast::{AnnounceError, Broadcast, BroadcastWriter, SourceTracks, VideoTrackInfo};
use mediapack::{MediaEvent, Timestamp};
use moqt::RequestErrorCode;

use crate::{
    listen::{
        credential::StreamKeys,
        renditions::RenditionFanout,
        stats_panel::{ConnectionRegistry, Registration},
        wall_clock,
    },
    relay_target::{PublishError, RelaySession, RelayTarget, SessionToken},
};

#[derive(Clone)]
pub struct IngestOptions {
    pub relay: Option<RelayTarget>,
    pub transcode: bool,
    pub stats: Option<ConnectionRegistry>,
    pub stream_keys: StreamKeys,
}

impl IngestOptions {
    pub async fn publisher(
        &self,
        label: String,
        namespace: Vec<String>,
        token: SessionToken,
    ) -> Result<IngestPublisher, PublishError> {
        let relayed = match &self.relay {
            Some(target) => {
                let relay = target.connect(token).await?;
                let broadcast = Broadcast::new(&relay.session, namespace);
                broadcast.announce().await.map_err(announce_failure)?;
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

fn announce_failure(error: AnnounceError) -> PublishError {
    match &error {
        AnnounceError::Request { failure, .. }
            if matches!(
                failure.code(),
                RequestErrorCode::Unauthorized | RequestErrorCode::ExpiredAuthToken
            ) =>
        {
            PublishError::Refused(error.into())
        }
        _ => PublishError::Failed(error.into()),
    }
}

pub struct IngestPublisher {
    relayed: Option<RelayedStream>,
    transcode: bool,
}

struct RelayedStream {
    writer: BroadcastWriter,
    renditions: Option<RenditionFanout>,
    _registration: Option<Registration>,
    _relay: RelaySession,
}

impl IngestPublisher {
    pub fn push(&mut self, event: MediaEvent) -> Result<()> {
        self.push_arrived(event, wall_clock())
    }

    pub fn push_arrived(&mut self, event: MediaEvent, arrived_at: Timestamp) -> Result<()> {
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
        stream.writer.push_arrived(event, arrived_at)?;
        if let (Some(renditions), Some(sample)) = (&stream.renditions, rendition_sample) {
            renditions.push(sample);
        }
        Ok(())
    }
}
