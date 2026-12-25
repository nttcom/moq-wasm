use bytes::BytesMut;

use super::{ControlChannel, encode_error, messages};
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

impl ControlChannel {
    /// draft-23 has no subscription parameters in PUBLISH_OK: the ones that
    /// differ from the PUBLISH and the defaults follow in a REQUEST_UPDATE.
    pub(super) async fn update_after_publish_ok(
        &self,
        publish_ok: &PublishOk,
    ) -> Result<(), TransportSendError> {
        let published_forward = self
            .requests()
            .incoming
            .get(&publish_ok.request_id)
            .is_none_or(|stream| stream.terms.publish_forward);
        let reservation = self.reserve_request_id().await;
        let update = messages::encode_publish_ok_update(
            reservation.request_id(),
            publish_ok,
            published_forward,
        )
        .map_err(encode_error)?;
        match update {
            Some(message) => self
                .send_request_update(reservation, publish_ok.request_id, message)
                .await
                .map(drop),
            None => Ok(()),
        }
    }

    pub(crate) async fn send_subscribe_update(
        &self,
        reservation: RequestIdReservation<'_>,
        update: SubscribeUpdate,
    ) -> Result<UpdateAnswer, TransportSendError> {
        debug_assert_eq!(update.request_id, reservation.request_id());
        let message = messages::encode_request_update(self.revision, update.request_id, &update)
            .map_err(encode_error)?;
        self.send_request_update(reservation, update.subscription_request_id, message)
            .await
    }

    pub(crate) async fn send_new_group_request(
        &self,
        reservation: RequestIdReservation<'_>,
        subscription_request_id: RequestId,
        new_group_request: u64,
    ) -> Result<(), TransportSendError> {
        let message = messages::encode_new_group_request(
            self.revision,
            reservation.request_id(),
            new_group_request,
        )
        .map_err(encode_error)?;
        self.send_request_update(reservation, subscription_request_id, message)
            .await
            .map(drop)
    }

    pub(crate) async fn send_range_filter_update(
        &self,
        reservation: RequestIdReservation<'_>,
        subscription_request_id: RequestId,
        update: &RangeFilterUpdate,
    ) -> Result<UpdateAnswer, TransportSendError> {
        let message =
            messages::encode_range_filter_update(self.revision, reservation.request_id(), update)
                .map_err(encode_error)?;
        self.send_request_update(reservation, subscription_request_id, message)
            .await
    }

    pub(super) async fn send_request_update(
        &self,
        reservation: RequestIdReservation<'_>,
        subscription_request_id: RequestId,
        message: BytesMut,
    ) -> Result<UpdateAnswer, TransportSendError> {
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
        // Held until the update is queued, so that two senders cannot take
        // the last credit.
        let _admission = stream
            .update_waiters
            .admit(self.max_request_updates)
            .await
            .map_err(|_| TransportSendError::SessionError {
                reason: "the peer answered none of its MAX_REQUEST_UPDATES updates in time"
                    .to_string(),
            })?;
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
