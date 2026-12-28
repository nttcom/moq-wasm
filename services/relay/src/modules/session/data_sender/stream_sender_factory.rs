use futures::future::BoxFuture;

use crate::modules::session::{data_sender::DataSender, data_sender::stream_sender::StreamSender};

pub(crate) trait StreamSenderFactory: Send + Sync + 'static {
    fn next(
        &self,
        priority: moqt::object::StreamPriority,
    ) -> BoxFuture<'_, anyhow::Result<Box<dyn DataSender>>>;
}

impl StreamSenderFactory for moqt::object::StreamDataSenderFactory {
    fn next(
        &self,
        priority: moqt::object::StreamPriority,
    ) -> BoxFuture<'_, anyhow::Result<Box<dyn DataSender>>> {
        Box::pin(async move {
            let sender = moqt::object::StreamDataSenderFactory::next(self, priority).await?;
            Ok(Box::new(StreamSender::new(sender)) as Box<dyn DataSender>)
        })
    }
}
