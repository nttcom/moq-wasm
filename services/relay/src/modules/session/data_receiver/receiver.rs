use moqt::object::{MalformedTrackError, Object, TrackData};

use crate::modules::session::data_receiver::stream_receiver::StreamReceiver;

/// What an upstream subscription delivers next.
pub(crate) enum UpstreamData {
    Subgroup(Box<dyn StreamReceiver>),
    Datagram(Object),
}

#[async_trait::async_trait]
pub(crate) trait DataReceiver: Send + 'static {
    /// `None` once the subscription ended.
    async fn next(&mut self) -> Result<Option<UpstreamData>, MalformedTrackError>;

    /// `false` for a draft-18 subscription, whose duplicates may differ in
    /// status.
    fn compares_duplicate_status(&self) -> bool;
}

#[async_trait::async_trait]
impl DataReceiver for moqt::object::DataReceiver {
    async fn next(&mut self) -> Result<Option<UpstreamData>, MalformedTrackError> {
        Ok(moqt::object::DataReceiver::next(self)
            .await?
            .map(|data| match data {
                TrackData::Subgroup(stream) => {
                    UpstreamData::Subgroup(Box::new(stream.into_parts()))
                }
                TrackData::Datagram(object) => UpstreamData::Datagram(object),
            }))
    }

    fn compares_duplicate_status(&self) -> bool {
        moqt::object::DataReceiver::compares_duplicate_status(self)
    }
}
