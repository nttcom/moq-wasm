use moqt::{
    fetch::{RangeStatus, UnknownRange},
    object::DataStreamResetCode,
};
#[async_trait::async_trait]
pub(crate) trait FetchSender: 'static + Send + Sync {
    async fn send(&self, object: moqt::object::Object) -> anyhow::Result<()>;
    async fn omit(&self);
    async fn report_unknown_range(
        &self,
        last: moqt::object::Location,
    ) -> anyhow::Result<UnknownRange>;
    async fn close(&self) -> anyhow::Result<()>;
    async fn reset(&self, error_code: DataStreamResetCode) -> anyhow::Result<()>;
    async fn cancel(&self) -> anyhow::Result<()>;
}

#[async_trait::async_trait]
impl FetchSender for moqt::fetch::FetchDataSender {
    async fn send(&self, object: moqt::object::Object) -> anyhow::Result<()> {
        self.send_object(&object).await
    }

    async fn omit(&self) {
        self.omit_object().await;
    }

    async fn report_unknown_range(
        &self,
        last: moqt::object::Location,
    ) -> anyhow::Result<UnknownRange> {
        moqt::fetch::FetchDataSender::report_gap(self, &[(last, RangeStatus::Unknown)]).await
    }

    async fn close(&self) -> anyhow::Result<()> {
        self.close().await
    }

    async fn reset(&self, error_code: DataStreamResetCode) -> anyhow::Result<()> {
        self.reset(error_code).await
    }

    async fn cancel(&self) -> anyhow::Result<()> {
        moqt::fetch::FetchDataSender::cancel(self).await
    }
}
