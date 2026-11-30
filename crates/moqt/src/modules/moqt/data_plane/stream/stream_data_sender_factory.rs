use crate::modules::moqt::{
    data_plane::{
        stream::stream_data_sender::{StreamDataSender, WireStream},
        stream_priority::StreamPriority,
    },
    domains::send_targets::SendTargets,
};

pub struct StreamDataSenderFactory {
    targets: SendTargets,
}

impl StreamDataSenderFactory {
    pub(crate) fn new(targets: SendTargets) -> Self {
        Self { targets }
    }

    /// A stream at `priority` on every connection the track goes to now; a
    /// connection a migration adds takes the track from the next subgroup on.
    /// Each connection opens its waiting streams in `priority` order, so a
    /// higher-priority stream takes the next stream credit the peer grants.
    /// Fails when no connection opened a stream.
    pub async fn next(&self, priority: StreamPriority) -> anyhow::Result<StreamDataSender> {
        let mut streams = Vec::new();
        let mut failure = None;
        for (connection, track_alias) in self.targets.resolve() {
            match connection.open_uni(priority.transport_priority()).await {
                Ok(send_stream) => streams.push(WireStream::new(
                    connection.control.version(),
                    track_alias,
                    send_stream,
                    &connection.unacknowledged_streams,
                )),
                Err(error) => failure = Some(error),
            }
        }
        if streams.is_empty() {
            return Err(failure.unwrap_or_else(|| anyhow::anyhow!("the track has no connection")));
        }
        let sender = StreamDataSender::on_streams(streams);
        sender.set_priority(priority).await?;
        Ok(sender)
    }
}
