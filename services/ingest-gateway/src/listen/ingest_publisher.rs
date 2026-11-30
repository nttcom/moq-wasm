use anyhow::Result;
use broadcast::{
    Broadcast, BroadcastWriter, MoqtTarget, RelayConnection, SourceTracks, TokenRefreshTask,
    VideoTrackInfo,
};
use mediapack::MediaEvent;

use crate::{
    listen::{
        renditions::RenditionFanout,
        stats_panel::{ConnectionRegistry, Registration},
    },
    token_renewal::TokenRenewal,
};

#[derive(Clone)]
pub struct IngestOptions {
    pub moqt: Option<MoqtTarget>,
    pub token_renewal: TokenRenewal,
    pub transcode: bool,
    pub stats: Option<ConnectionRegistry>,
}

/// A relay connection kept together with its stats panel entry and token
/// renewal task.
pub struct IngestConnection {
    pub connection: RelayConnection,
    _registration: Option<Registration>,
    _token_refresh: Option<TokenRefreshTask>,
}

impl IngestOptions {
    /// A connection to the relay, shown on the stats panel under `label`.
    /// `token`, carried by the stream, replaces `--auth-token`. The token in
    /// use is renewed when it is a temporary app's and `--temporary-apps-url`
    /// is set.
    pub fn connect(&self, label: String, token: Option<String>) -> IngestConnection {
        let target = self.moqt.clone().map(|target| MoqtTarget {
            auth_token: token.or(target.auth_token),
            ..target
        });
        let token = target.as_ref().and_then(|target| target.auth_token.clone());
        let connection = RelayConnection::new(target);
        let registration = self
            .stats
            .as_ref()
            .map(|registry| registry.register(label, &connection));
        let token_refresh =
            token.and_then(|token| self.token_renewal.run_for_connection(&connection, &token));
        IngestConnection {
            connection,
            _registration: registration,
            _token_refresh: token_refresh,
        }
    }
}

pub struct IngestPublisher {
    writer: BroadcastWriter,
    transcode: bool,
    renditions: Option<RenditionFanout>,
}

impl IngestPublisher {
    pub fn new(broadcast: Broadcast, transcode: bool) -> Self {
        Self {
            writer: BroadcastWriter::run(broadcast, SourceTracks::default()),
            transcode,
            renditions: None,
        }
    }

    pub fn push(&mut self, event: MediaEvent) -> Result<()> {
        let rendition_sample = match &event {
            MediaEvent::VideoConfig(config) if self.transcode && self.renditions.is_none() => {
                config.avc()?;
                let source = VideoTrackInfo::from_config(config, "Video".to_string())?;
                self.renditions = RenditionFanout::run(&self.writer, &source);
                None
            }
            MediaEvent::Video(sample) => Some(sample.clone()),
            _ => None,
        };
        // The writer numbers a keyframe's group, which the renditions look up,
        // so it gets the sample before the transcoder.
        self.writer.push(event)?;
        if let (Some(renditions), Some(sample)) = (&self.renditions, rendition_sample) {
            renditions.push(sample);
        }
        Ok(())
    }
}
