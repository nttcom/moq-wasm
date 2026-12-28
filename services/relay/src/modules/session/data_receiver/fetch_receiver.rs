use futures::future::BoxFuture;
use moqt::object::StreamReceiveError;

pub(crate) trait UpstreamFetchReceiver: Send + 'static {
    fn receive(&mut self) -> BoxFuture<'_, Result<moqt::fetch::Fetch, StreamReceiveError>>;

    /// `false` for a draft-14 response, whose datagram objects arrive in
    /// the subgroup of their Object ID.
    fn carries_forwarding_preference(&self) -> bool;

    /// `false` for a draft-18 response, whose duplicates may differ in
    /// status.
    fn compares_duplicate_status(&self) -> bool;
}

impl UpstreamFetchReceiver for moqt::fetch::FetchDataReceiver {
    fn receive(&mut self) -> BoxFuture<'_, Result<moqt::fetch::Fetch, StreamReceiveError>> {
        Box::pin(async move { self.receive().await })
    }

    fn carries_forwarding_preference(&self) -> bool {
        moqt::fetch::FetchDataReceiver::carries_forwarding_preference(self)
    }

    fn compares_duplicate_status(&self) -> bool {
        moqt::fetch::FetchDataReceiver::compares_duplicate_status(self)
    }
}
