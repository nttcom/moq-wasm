use std::sync::Arc;

use crate::modules::moqt::domains::subscription::LastSubscribeUpdate;
use crate::modules::moqt::{
    data_plane::{
        immutable_properties, malformed_track_error::MalformedTrackError,
        object::canonical_object::Object, object_ledger::ObjectLedger,
        stream::stream_data_receiver::StreamDataReceiver,
    },
    runtime::dispatch::incoming_object::{IncomingObject, IncomingObjectReceiver},
};

#[derive(Debug)]
pub enum TrackData {
    Subgroup(StreamDataReceiver),
    Datagram(Object),
}

#[derive(Debug)]
pub struct DataReceiver {
    pub track_alias: u64,
    receiver: IncomingObjectReceiver,
    ledger: Arc<ObjectLedger>,
    subscription: Option<LastSubscribeUpdate>,
}

impl DataReceiver {
    pub(crate) fn new(
        track_alias: u64,
        receiver: IncomingObjectReceiver,
        ledger: Arc<ObjectLedger>,
    ) -> Self {
        Self {
            track_alias,
            receiver,
            ledger,
            subscription: None,
        }
    }

    pub(crate) fn filtered_by(&mut self, subscription: LastSubscribeUpdate) {
        self.subscription = Some(subscription);
    }

    /// Waits for the next subgroup stream or datagram; `None` once the
    /// subscription has ended. Fails when a datagram conflicts with an earlier
    /// copy of its object. A subgroup stream's objects are checked as they are
    /// read from it.
    pub async fn next(&mut self) -> Result<Option<TrackData>, MalformedTrackError> {
        let Some(incoming) = self.receiver.recv().await else {
            return Ok(None);
        };
        let version = incoming.version();
        Ok(Some(match incoming {
            IncomingObject::Subgroup(mut receiver) => {
                receiver.check_with(self.ledger.clone());
                if let Some(subscription) = &self.subscription {
                    receiver.filtered_by(subscription.clone());
                }
                TrackData::Subgroup(receiver)
            }
            IncomingObject::Datagram(datagram) => {
                immutable_properties::check(version, &datagram.object)?;
                self.ledger.check(&datagram.object)?;
                TrackData::Datagram(datagram.object)
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use crate::object::StreamPriority;
    use crate::{
        Version,
        modules::test_support::{
            PublishedTrack, data_receiver, datagram_object, next_datagram, object_with_extensions,
            published_track, published_track_over, within,
        },
        object::{
            DataReceiver, ForwardingPreference, ObjectStatus, SubgroupObjectSender, SubgroupStart,
        },
    };

    async fn send_datagram(track: &PublishedTrack, group_id: u64) {
        let mut object = datagram_object();
        object.location.group_id = group_id;
        track
            .client
            .publisher()
            .create_datagram(&track.published)
            .send_object(&object)
            .await
            .unwrap();
    }

    async fn open_stream(track: &PublishedTrack, group_id: u64) -> SubgroupObjectSender {
        track
            .client
            .publisher()
            .create_stream(&track.published)
            .next(StreamPriority::NEUTRAL)
            .await
            .unwrap()
            .start(SubgroupStart {
                group_id,
                subgroup_id: 0,
                publisher_priority: 128,
                ends_group: false,
            })
            .await
            .unwrap()
    }

    async fn next_group(receiver: &mut DataReceiver) -> (bool, u64) {
        match within(receiver.next()).await.unwrap() {
            Some(super::TrackData::Subgroup(stream)) => (false, stream.group_id()),
            Some(super::TrackData::Datagram(object)) => (true, object.location.group_id),
            None => panic!("the subscription ended"),
        }
    }

    async fn assert_payload_datagram_round_trip(name: &str, ends_group: bool) {
        // Arrange
        let track = published_track(name).await;
        let publisher = track.client.publisher();
        let mut sender = publisher.create_datagram(&track.published);
        let mut object = object_with_extensions();
        object.forwarding = ForwardingPreference::Datagram;
        object.ends_group = ends_group;
        let mut receiver = data_receiver(&track.server, &track.accepted).await;

        // Act
        let received = within(async {
            sender.send_object(&object).await.unwrap();
            next_datagram(&mut receiver).await
        })
        .await;

        // Assert
        assert_eq!(received, object);
    }

    #[tokio::test]
    async fn payload_datagrams_preserve_object_properties() {
        assert_payload_datagram_round_trip("datagram-object-properties", false).await;
    }

    #[tokio::test]
    async fn payload_datagrams_preserve_the_end_of_group_marker() {
        assert_payload_datagram_round_trip("datagram-end-of-group", true).await;
    }

    #[tokio::test]
    async fn empty_datagrams_preserve_normal_and_non_normal_object_statuses() {
        // Arrange
        let track = published_track("datagram-empty-object-statuses").await;
        let publisher = track.client.publisher();
        let mut sender = publisher.create_datagram(&track.published);
        let mut object = object_with_extensions();
        object.forwarding = ForwardingPreference::Datagram;
        object.payload = Default::default();
        let mut next_normal = object.clone();
        next_normal.location.object_id += 1;
        let mut end_of_group = next_normal.clone();
        end_of_group.location.object_id += 1;
        end_of_group.status = ObjectStatus::EndOfGroup;
        // draft-18 §11.2.1.1: only a Normal object has properties.
        end_of_group.extension_headers = Default::default();
        let mut end_of_track = end_of_group.clone();
        end_of_track.location.group_id += 1;
        end_of_track.location.object_id = 0;
        end_of_track.status = ObjectStatus::EndOfTrack;
        let expected = [object, next_normal, end_of_group, end_of_track];
        let mut receiver = data_receiver(&track.server, &track.accepted).await;

        // Act
        let received = within(async {
            for object in &expected {
                sender.send_object(object).await.unwrap();
            }
            let mut received = Vec::new();
            for _ in &expected {
                received.push(next_datagram(&mut receiver).await);
            }
            received
        })
        .await;

        // Assert
        assert_eq!(received, expected);
    }

    #[tokio::test]
    async fn a_draft18_track_delivers_a_subgroup_stream_after_a_datagram() {
        // Arrange
        let track = published_track_over(
            "data-receiver-draft18-datagram-then-stream",
            Version::Draft18,
        )
        .await;
        let mut receiver = data_receiver(&track.server, &track.accepted).await;
        send_datagram(&track, 0).await;
        let first = next_group(&mut receiver).await;

        // Act
        let _stream = open_stream(&track, 1).await;
        let second = next_group(&mut receiver).await;
        send_datagram(&track, 2).await;
        let third = next_group(&mut receiver).await;

        // Assert: true marks a datagram; the subscription goes on after the mix
        assert_eq!([first, second, third], [(true, 0), (false, 1), (true, 2)]);
    }

    #[tokio::test]
    async fn a_draft18_track_delivers_a_datagram_after_a_subgroup_stream() {
        // Arrange
        let track = published_track_over(
            "data-receiver-draft18-stream-then-datagram",
            Version::Draft18,
        )
        .await;
        let mut receiver = data_receiver(&track.server, &track.accepted).await;
        let _first_stream = open_stream(&track, 0).await;
        let first = next_group(&mut receiver).await;

        // Act
        send_datagram(&track, 1).await;
        let second = next_group(&mut receiver).await;
        let _third_stream = open_stream(&track, 2).await;
        let third = next_group(&mut receiver).await;

        // Assert: true marks a datagram; the subscription goes on after the mix
        assert_eq!([first, second, third], [(false, 0), (true, 1), (false, 2)]);
    }
}
