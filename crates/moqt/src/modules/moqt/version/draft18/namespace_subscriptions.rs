use std::{cmp::Reverse, collections::HashSet};

use super::{
    ControlChannel, PendingResponse, RequestStream, RequestStreamKind, Requests, encode_error,
    messages,
};
use crate::modules::moqt::names::TrackNamespace;
use crate::{
    RequestFailure,
    modules::{
        moqt::{
            control_plane::enums::{RequestId, ResponseMessage},
            data_plane::stream::stream_sender::StreamSender,
        },
        transport::transport_send_stream::TransportSendError,
    },
};

/// Where the namespace subscription tests pause a namespace write: after the
/// NAMESPACE message is written and before the namespace is recorded advertised.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NamespaceAdvertiseStep {
    AcceptInsert,
    AdvertiseInsert,
}

impl ControlChannel {
    pub(super) fn forget_advertised(&self, subscription_request_id: RequestId) {
        self.requests()
            .advertised
            .retain(|_, request_id| *request_id != subscription_request_id);
    }

    /// The incoming namespace subscription a NAMESPACE for `namespace` goes
    /// to: the accepted one, else the pending one that came first, as the
    /// later of two overlapping subscriptions is refused (draft-18 §10.18).
    /// The Request ID is its key in `Requests::incoming`.
    pub(super) fn namespace_subscription_id(
        requests: &Requests,
        namespace: &TrackNamespace,
    ) -> Option<(RequestId, usize)> {
        requests
            .incoming
            .iter()
            .filter_map(|(&request_id, stream)| {
                let prefix = stream.kind.namespace_prefix_of(namespace)?;
                Some((
                    request_id,
                    *stream.answer_written.borrow(),
                    prefix.fields().len(),
                ))
            })
            .max_by_key(|&(request_id, accepted, _)| (accepted, Reverse(request_id)))
            .map(|(request_id, _, fields)| (request_id, fields))
    }

    pub(super) fn namespace_subscription(
        &self,
        namespace: &TrackNamespace,
    ) -> Option<(RequestId, RequestStream, usize)> {
        let requests = self.requests();
        let (request_id, prefix_len) = Self::namespace_subscription_id(&requests, namespace)?;
        let stream = requests.incoming.get(&request_id)?.clone();
        Some((request_id, stream, prefix_len))
    }

    pub(super) fn held_namespaces(
        requests: &mut Requests,
        subscription_request_id: RequestId,
    ) -> Option<&mut HashSet<TrackNamespace>> {
        requests
            .incoming
            .get_mut(&subscription_request_id)?
            .held_namespaces
            .as_mut()
    }

    pub(super) async fn accept_namespace_subscription(
        &self,
        request_id: RequestId,
    ) -> Result<(), TransportSendError> {
        let _namespace_writes = self.namespace_writes.lock().await;
        let message = messages::encode_empty_request_ok();
        self.send_on_incoming(request_id, message, false).await?;
        let held = self
            .requests()
            .incoming
            .get_mut(&request_id)
            .and_then(|stream| Some((stream.held_namespaces.take()?, stream.clone())));
        let Some((held_namespaces, stream)) = held else {
            return Ok(());
        };
        for namespace in held_namespaces {
            let Some(prefix) = stream.kind.namespace_prefix_of(&namespace) else {
                continue;
            };
            let message = messages::encode_namespace(
                messages::NAMESPACE,
                &namespace.fields_from(prefix.fields().len()),
            )
            .map_err(encode_error)?;
            stream.sender.send(&message).await?;
            #[cfg(test)]
            self.namespace_advertise_steps
                .before(NamespaceAdvertiseStep::AcceptInsert)
                .await;
            self.record_advertised(namespace, request_id);
        }
        Ok(())
    }

    /// Records `namespace` against `subscription_request_id` only while that
    /// request is still incoming, so a concurrent peer withdrawal cannot leave
    /// the namespace advertised on an ended request.
    fn record_advertised(&self, namespace: TrackNamespace, subscription_request_id: RequestId) {
        let mut requests = self.requests();
        if requests.incoming.contains_key(&subscription_request_id) {
            requests
                .advertised
                .insert(namespace, subscription_request_id);
        }
    }

    pub(super) async fn advertise_namespace(
        &self,
        namespace: &TrackNamespace,
    ) -> Result<Option<PendingResponse>, RequestFailure> {
        let _namespace_writes = self.namespace_writes.lock().await;
        let Some((subscription_request_id, stream, prefix_len)) =
            self.namespace_subscription(namespace)
        else {
            return Ok(None);
        };
        let accepted = PendingResponse::resolved(ResponseMessage::PublishNamespaceOk);
        if self.requests().advertised.get(namespace) == Some(&subscription_request_id) {
            return Ok(Some(accepted));
        }
        if let Some(held_namespaces) =
            Self::held_namespaces(&mut self.requests(), subscription_request_id)
        {
            held_namespaces.insert(namespace.clone());
            return Ok(Some(accepted));
        }
        let message =
            messages::encode_namespace(messages::NAMESPACE, &namespace.fields_from(prefix_len))
                .map_err(|_| RequestFailure::ProtocolViolation("namespace could not be encoded"))?;
        stream.sender.send(&message).await?;
        #[cfg(test)]
        self.namespace_advertise_steps
            .before(NamespaceAdvertiseStep::AdvertiseInsert)
            .await;
        self.record_advertised(namespace.clone(), subscription_request_id);
        Ok(Some(accepted))
    }

    pub(super) async fn move_namespace_subscription(
        &self,
        request_id: RequestId,
        kind: &RequestStreamKind,
        prefix: TrackNamespace,
        sender: &StreamSender,
    ) -> RequestStreamKind {
        let moved = kind.with_namespace_prefix(prefix);
        let _namespace_writes = self.namespace_writes.lock().await;
        {
            let mut requests = self.requests();
            if let Some(stream) = requests.incoming.get_mut(&request_id) {
                stream.kind = moved.clone();
            }
            requests.advertised.retain(|namespace, subscription| {
                *subscription != request_id || moved.namespace_prefix_of(namespace).is_some()
            });
        }
        if let Ok(message) = messages::encode_empty_request_ok()
            && let Err(error) = sender.send(&message).await
        {
            tracing::debug!(%error, "could not answer REQUEST_UPDATE");
        }
        moved
    }
}
