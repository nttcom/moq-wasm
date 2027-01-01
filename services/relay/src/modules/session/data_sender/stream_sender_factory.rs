use futures::future::BoxFuture;

use crate::modules::session::{data_sender::DataSender, data_sender::stream_sender::StreamSender};

pub(crate) trait StreamSenderFactory: Send + Sync + 'static {
    fn next(
        &self,
        priority: moqt::object::StreamPriority,
    ) -> BoxFuture<'_, anyhow::Result<Box<dyn DataSender>>>;

    /// Resolves once an open of the session waits for the subscriber's stream
    /// credit, not only for the opens ahead of it.
    fn out_of_credit(&self) -> BoxFuture<'_, ()>;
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

    fn out_of_credit(&self) -> BoxFuture<'_, ()> {
        Box::pin(moqt::object::StreamDataSenderFactory::out_of_credit(self))
    }
}
