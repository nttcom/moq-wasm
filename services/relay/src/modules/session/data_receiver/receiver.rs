use futures::future::BoxFuture;
use moqt::object::{MalformedTrackError, Object, TrackData};

use crate::modules::session::data_receiver::stream_receiver::StreamReceiver;

pub(crate) enum UpstreamData {
    Subgroup(Box<dyn StreamReceiver>),
    Datagram(Object),
}

pub(crate) trait DataReceiver: Send + 'static {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<UpstreamData>, MalformedTrackError>>;

    /// `false` for a draft-18 subscription, whose duplicates may differ in
    /// status.
    fn compares_duplicate_status(&self) -> bool;
}

impl DataReceiver for moqt::object::DataReceiver {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<UpstreamData>, MalformedTrackError>> {
        Box::pin(async move {
            Ok(moqt::object::DataReceiver::next(self)
                .await?
                .map(|data| match data {
                    TrackData::Subgroup(stream) => {
                        UpstreamData::Subgroup(Box::new(stream.into_parts()))
                    }
                    TrackData::Datagram(object) => UpstreamData::Datagram(object),
                }))
        })
    }

    fn compares_duplicate_status(&self) -> bool {
        moqt::object::DataReceiver::compares_duplicate_status(self)
    }
}
