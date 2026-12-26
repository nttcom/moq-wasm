use bytes::BytesMut;
use tokio::sync::OwnedMutexGuard;

use super::{ControlChannel, RequestStream, encode_error, messages};
use crate::modules::{
    moqt::{
        control_plane::{
            control_messages::messages::{
                parameters::range_filter::RangeFilterUpdate, publish_ok::PublishOk,
                subscribe_update::SubscribeUpdate,
            },
            enums::RequestId,
        },
        version::{RequestIdReservation, UpdateAnswer, update_answer::UpdateOutcome},
    },
    transport::transport_send_stream::TransportSendError,
};

/// The credit one REQUEST_UPDATE takes on its stream, held until the update
/// is written so that two senders cannot take the last one. Take it before the
/// Request ID reservation: it waits for the peer, and every new request waits
/// for the reservation.
pub(crate) struct UpdateCredit {
    stream: RequestStream,
    _admission: OwnedMutexGuard<()>,
}

impl ControlChannel {
    pub(crate) async fn admit_update(
        &self,
        subscription_request_id: RequestId,
    ) -> Result<UpdateCredit, TransportSendError> {
        let stream = {
            let requests = self.requests();
            requests
                .outgoing
                .get(&subscription_request_id)
                .or_else(|| requests.incoming.get(&subscription_request_id))
                .cloned()
        };
        let Some(stream) = stream else {
            return Err(TransportSendError::ClosedStream);
        };
        let admission = stream
            .update_waiters
            .admit(self.max_request_updates)
            .await?;
        Ok(UpdateCredit {
            stream,
            _admission: admission,
        })
    }

    /// draft-23 has no subscription parameters in PUBLISH_OK: the ones that
    /// differ from the PUBLISH and the defaults follow in a REQUEST_UPDATE.
    /// Call it after writing PUBLISH_OK: a subscription that ended meanwhile
    /// takes no update and is no failure.
    pub(super) async fn update_after_publish_ok(
        &self,
        publish_ok: &PublishOk,
    ) -> Result<(), TransportSendError> {
        let (published_forward, published) = self
            .requests()
            .incoming
            .get(&publish_ok.request_id)
            .map_or((true, Default::default()), |stream| {
                (stream.terms.publish_forward, stream.terms.publish_settings)
            });
        let changes = messages::publish_ok_changes(publish_ok, published_forward, published);
        // A Request ID and an update credit are only for an update to send.
        if changes.is_empty() {
            return Ok(());
        }
        let sent = async {
            let credit = self.admit_update(publish_ok.request_id).await?;
            let reservation = self.reserve_request_id().await;
            let message = messages::encode_publish_ok_update(reservation.request_id(), &changes)
                .map_err(encode_error)?;
            self.send_request_update(credit, reservation, message)
                .await
                .map(drop)
        }
        .await;
        match sent {
            // The publisher ended the subscription.
            Err(TransportSendError::ClosedStream | TransportSendError::Stopped { .. }) => Ok(()),
            sent => sent,
        }
    }

    pub(crate) async fn send_subscribe_update(
        &self,
        credit: UpdateCredit,
        reservation: RequestIdReservation<'_>,
        update: SubscribeUpdate,
    ) -> Result<UpdateAnswer, TransportSendError> {
        debug_assert_eq!(update.request_id, reservation.request_id());
        let message = messages::encode_request_update(self.revision, update.request_id, &update)
            .map_err(encode_error)?;
        self.send_request_update(credit, reservation, message).await
    }

    pub(crate) async fn send_new_group_request(
        &self,
        credit: UpdateCredit,
        reservation: RequestIdReservation<'_>,
        new_group_request: u64,
    ) -> Result<(), TransportSendError> {
        let message = messages::encode_new_group_request(
            self.revision,
            reservation.request_id(),
            new_group_request,
        )
        .map_err(encode_error)?;
        self.send_request_update(credit, reservation, message)
            .await
            .map(drop)
    }

    pub(crate) async fn send_range_filter_update(
        &self,
        credit: UpdateCredit,
        reservation: RequestIdReservation<'_>,
        update: &RangeFilterUpdate,
    ) -> Result<UpdateAnswer, TransportSendError> {
        let message =
            messages::encode_range_filter_update(self.revision, reservation.request_id(), update)
                .map_err(encode_error)?;
        self.send_request_update(credit, reservation, message).await
    }

    pub(super) async fn send_request_update(
        &self,
        credit: UpdateCredit,
        reservation: RequestIdReservation<'_>,
        message: BytesMut,
    ) -> Result<UpdateAnswer, TransportSendError> {
        let stream = &credit.stream;
        let queued = stream.sender.queue(message).await;
        let update = stream.update_waiters.enqueue();
        let write = queued.write();
        self.consume(reservation);
        if let Err(error) = write.await {
            update.withdraw_unwritten();
            return Err(error);
        }
        Ok(update.written())
    }

    pub(super) fn answer_update(&self, request_id: RequestId, outcome: UpdateOutcome) {
        let waiters = {
            let requests = self.requests();
            requests
                .outgoing
                .get(&request_id)
                .or_else(|| requests.incoming.get(&request_id))
                .map(|stream| stream.update_waiters.clone())
        };
        if let Some(waiters) = waiters {
            waiters.answer_front(outcome);
        }
    }
}

#[cfg(test)]
mod model_based_tests;
