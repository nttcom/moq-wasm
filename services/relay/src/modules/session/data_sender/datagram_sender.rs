use futures::future::BoxFuture;
use moqt::object::{DatagramDelivery, Object};

pub(crate) trait DatagramSender: 'static + Send + Sync {
    fn send(&mut self, object: Object) -> BoxFuture<'_, anyhow::Result<DatagramDelivery>>;
}

impl DatagramSender for moqt::object::DatagramSender {
    fn send(&mut self, object: Object) -> BoxFuture<'_, anyhow::Result<DatagramDelivery>> {
        Box::pin(async move { self.send_object(&object).await })
    }
}
