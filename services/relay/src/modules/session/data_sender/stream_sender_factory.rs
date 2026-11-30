use crate::modules::session::{data_sender::DataSender, data_sender::stream_sender::StreamSender};

/// Opens the subgroup streams of one subscription. The session opens its
/// waiting streams in `priority` order, whichever subscription they serve.
#[async_trait::async_trait]
pub(crate) trait StreamSenderFactory: Send + Sync + 'static {
    async fn next(
        &self,
        priority: moqt::object::StreamPriority,
    ) -> anyhow::Result<Box<dyn DataSender>>;
}

#[async_trait::async_trait]
impl StreamSenderFactory for moqt::object::StreamDataSenderFactory {
    async fn next(
        &self,
        priority: moqt::object::StreamPriority,
    ) -> anyhow::Result<Box<dyn DataSender>> {
        let sender = moqt::object::StreamDataSenderFactory::next(self, priority).await?;
        Ok(Box::new(StreamSender::new(sender)))
    }
}
