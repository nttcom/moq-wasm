use super::{
    ControlChannel, PendingResponse, RequestStream, RequestStreamKind, encode_error, messages,
};
use crate::modules::moqt::names::TrackNamespace;
use crate::{
    RequestFailure,
    modules::{
        moqt::{
            control_plane::enums::ResponseMessage, data_plane::stream::stream_sender::StreamSender,
            domains::connection::WireRequestId,
        },
        transport::transport_send_stream::TransportSendError,
    },
};

/// Where the namespace subscription tests pause.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NamespaceAdvertiseStep {
    /// After REQUEST_OK, before the held namespaces are taken.
    AcceptTakeHeld,
    /// Before a held namespace's NAMESPACE is written.
    AcceptSend,
    /// After it, before the namespace is recorded advertised.
    AcceptInsert,
    /// As `AcceptInsert`, for a namespace advertised after the answer.
    AdvertiseInsert,
    /// Before this side ends its half of a request the peer ended.
    PeerEndClose,
}

impl ControlChannel {
    pub(super) fn forget_advertised(&self, subscription_request_id: WireRequestId) {
        self.requests()
            .advertised
            .retain(|_, request_id| *request_id != subscription_request_id);
    }

    /// The accepted namespace subscription a NAMESPACE for `namespace` goes to.
    fn accepted_namespace_subscription(
        &self,
        namespace: &TrackNamespace,
    ) -> Option<(WireRequestId, RequestStream, usize)> {
        self.requests()
            .incoming
            .iter()
            .filter(|(_, stream)| stream.held_namespaces.is_none())
            .find_map(|(&request_id, stream)| {
                let prefix = stream.kind.namespace_prefix_of(namespace)?;
                Some((request_id, stream.clone(), prefix.fields().len()))
            })
    }

    /// Holds `namespace` on every unanswered subscription covering it: only
    /// the application knows which of several overlapping ones it accepts
    /// (draft-18 §10.18). Returns whether there is one.
    fn hold_namespace(&self, namespace: &TrackNamespace) -> bool {
        let mut held = false;
        for stream in self.requests().incoming.values_mut() {
            if stream.kind.namespace_prefix_of(namespace).is_some()
                && let Some(held_namespaces) = &mut stream.held_namespaces
            {
                held_namespaces.insert(namespace.clone());
                held = true;
            }
        }
        held
    }

    pub(super) fn release_held_namespace(&self, namespace: &TrackNamespace) {
        for stream in self.requests().incoming.values_mut() {
            if let Some(held_namespaces) = &mut stream.held_namespaces {
                held_namespaces.remove(namespace);
            }
        }
    }

    pub(super) async fn accept_namespace_subscription(
        &self,
        request_id: WireRequestId,
    ) -> Result<(), TransportSendError> {
        let _namespace_writes = self.namespace_writes.lock().await;
        let message = messages::encode_empty_request_ok();
        self.send_on_incoming(request_id, message, false).await?;
        #[cfg(test)]
        self.namespace_advertise_steps
            .before(NamespaceAdvertiseStep::AcceptTakeHeld)
            .await;
        let held = self
            .requests()
            .incoming
            .get_mut(&request_id)
            .and_then(|stream| Some((stream.held_namespaces.take()?, stream.clone())));
        let Some((held_namespaces, stream)) = held else {
            return Ok(());
        };
        for namespace in held_namespaces {
            if self.requests().advertised.contains_key(&namespace) {
                continue;
            }
            let Some(prefix) = stream.kind.namespace_prefix_of(&namespace) else {
                continue;
            };
            let message = messages::encode_namespace(
                messages::NAMESPACE,
                &namespace.fields_from(prefix.fields().len()),
            )
            .map_err(encode_error)?;
            #[cfg(test)]
            self.namespace_advertise_steps
                .before(NamespaceAdvertiseStep::AcceptSend)
                .await;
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
    fn record_advertised(&self, namespace: TrackNamespace, subscription_request_id: WireRequestId) {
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
        let accepted = PendingResponse::resolved(ResponseMessage::PublishNamespaceOk);
        let Some((subscription_request_id, stream, prefix_len)) =
            self.accepted_namespace_subscription(namespace)
        else {
            return Ok(self.hold_namespace(namespace).then_some(accepted));
        };
        if self.requests().advertised.get(namespace) == Some(&subscription_request_id) {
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
        request_id: WireRequestId,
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

#[cfg(test)]
mod model_based_tests;
