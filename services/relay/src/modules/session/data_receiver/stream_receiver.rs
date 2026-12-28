use futures::future::BoxFuture;
use moqt::object::SubgroupPart;

pub(crate) trait StreamReceiver: Send + Sync + 'static {
    fn receive_object(
        &mut self,
    ) -> BoxFuture<'_, Result<Option<SubgroupPart>, moqt::object::StreamReceiveError>>;
}

impl StreamReceiver for moqt::object::SubgroupPartReceiver {
    fn receive_object(
        &mut self,
    ) -> BoxFuture<'_, Result<Option<SubgroupPart>, moqt::object::StreamReceiveError>> {
        Box::pin(async move {
            let part = self.receive().await?;
            if let Some(SubgroupPart::Header(start)) = &part {
                tracing::debug!(subgroup_header = ?start, "Received subgroup header");
            }
            Ok(part)
        })
    }
}
