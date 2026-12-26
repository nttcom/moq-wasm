use moqt::object::StreamReceiveError;

#[async_trait::async_trait]
pub(crate) trait UpstreamFetchReceiver: Send + 'static {
    async fn receive(&mut self) -> Result<moqt::fetch::Fetch, StreamReceiveError>;
}

#[async_trait::async_trait]
impl UpstreamFetchReceiver for moqt::fetch::FetchDataReceiver {
    async fn receive(&mut self) -> Result<moqt::fetch::Fetch, StreamReceiveError> {
        self.receive().await
    }
}
