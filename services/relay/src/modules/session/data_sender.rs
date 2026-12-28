pub(crate) mod datagram_sender;
pub(crate) mod fetch_sender;
pub(crate) mod stream_sender;
pub(crate) mod stream_sender_factory;

use futures::future::BoxFuture;
use moqt::object::{DataStreamResetCode, StreamPriority, SubgroupPart};

pub(crate) trait DataSender: 'static + Send + Sync {
    fn send_object(&mut self, object: SubgroupPart) -> BoxFuture<'_, anyhow::Result<()>>;

    fn set_priority(&mut self, priority: StreamPriority) -> BoxFuture<'_, anyhow::Result<()>>;

    fn close(&mut self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move { Ok(()) })
    }

    fn reset(&mut self, _error_code: DataStreamResetCode) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move { Ok(()) })
    }

    fn acknowledged(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {})
    }
}
