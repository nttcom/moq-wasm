use futures::future::BoxFuture;
use moqt::{fetch::UnknownRange, object::DataStreamResetCode};

pub(crate) trait FetchSender: 'static + Send + Sync {
    fn send(&self, object: moqt::object::Object) -> BoxFuture<'_, anyhow::Result<()>>;
    fn report_unknown_range(
        &self,
        last: moqt::object::Location,
    ) -> BoxFuture<'_, anyhow::Result<UnknownRange>>;
    fn close(&self) -> BoxFuture<'_, anyhow::Result<()>>;
    fn reset(&self, error_code: DataStreamResetCode) -> BoxFuture<'_, anyhow::Result<()>>;
    fn cancel(&self) -> BoxFuture<'_, anyhow::Result<()>>;
}

impl FetchSender for moqt::fetch::FetchDataSender {
    fn send(&self, object: moqt::object::Object) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move { self.send_object(&object).await })
    }

    fn report_unknown_range(
        &self,
        last: moqt::object::Location,
    ) -> BoxFuture<'_, anyhow::Result<UnknownRange>> {
        Box::pin(
            async move { moqt::fetch::FetchDataSender::report_unknown_range(self, last).await },
        )
    }

    fn close(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move { self.close().await })
    }

    fn reset(&self, error_code: DataStreamResetCode) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move { self.reset(error_code).await })
    }

    fn cancel(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move { moqt::fetch::FetchDataSender::cancel(self).await })
    }
}
