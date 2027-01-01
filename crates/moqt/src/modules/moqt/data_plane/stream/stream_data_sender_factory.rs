use crate::modules::{
    moqt::{
        data_plane::{
            stream::stream_data_sender::{StreamDataSender, WireStream},
            stream_priority::StreamPriority,
        },
        domains::send_targets::SendTargets,
    },
    transport::transport_send_stream::TransportSendError,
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
                // Usually the connection is gone, but Chromium also refuses a stream on
                // a healthy one once the peer's stream limit is used up. Typed as lost
                // either way, so a publisher drops the object instead of ending.
                Err(error) => failure = Some(format!("{error:#}")),
            }
        }
        if streams.is_empty() {
            let reason = failure.unwrap_or_else(|| "the track has no connection".to_string());
            return Err(TransportSendError::ConnectionLost { reason }.into());
        }
        let sender = StreamDataSender::on_streams(streams);
        sender.set_priority(priority).await?;
        Ok(sender)
    }
}
