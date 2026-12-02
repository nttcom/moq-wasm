//! The peer's SUBSCRIBE_NAMESPACE and SUBSCRIBE_TRACKS: which namespaces
//! went to each as NAMESPACE, and which wait for its REQUEST_OK.

use std::collections::HashSet;

use super::{
    ControlChannel, PendingResponse, RequestStream, RequestStreamKind, Requests, encode_error,
    messages,
};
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

impl ControlChannel {
    pub(super) fn forget_advertised(&self, subscription_request_id: RequestId) {
        self.requests()
            .advertised
            .retain(|_, request_id| *request_id != subscription_request_id);
    }

    /// The peer's SUBSCRIBE_NAMESPACE `namespace` falls under, with the
    /// length of its prefix.
    pub(super) fn namespace_subscription(
        &self,
        namespace: &[String],
    ) -> Option<(RequestId, RequestStream, usize)> {
        self.requests()
            .incoming
            .iter()
            .find_map(|(request_id, stream)| {
                let prefix = stream.kind.namespace_prefix_of(namespace)?;
                Some((*request_id, stream.clone(), prefix.len()))
            })
    }

    /// The namespaces held for the peer's unanswered SUBSCRIBE_NAMESPACE
    /// `namespace` falls under.
    pub(super) fn held_namespaces<'a>(
        requests: &'a mut Requests,
        namespace: &[String],
    ) -> Option<&'a mut HashSet<Vec<String>>> {
        requests
            .incoming
            .values_mut()
            .find(|stream| stream.kind.namespace_prefix_of(namespace).is_some())?
            .held_namespaces
            .as_mut()
    }

    /// REQUEST_OK for the peer's SUBSCRIBE_NAMESPACE or SUBSCRIBE_TRACKS
    /// `request_id`, then a NAMESPACE for each namespace held for it.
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
            let message =
                messages::encode_namespace(messages::NAMESPACE, &namespace[prefix.len()..])
                    .map_err(encode_error)?;
            stream.sender.send(&message).await?;
            self.requests().advertised.insert(namespace, request_id);
        }
        Ok(())
    }

    /// draft-14 announces a namespace to a namespace subscriber with
    /// PUBLISH_NAMESPACE; draft-18 sends NAMESPACE on the subscription's
    /// stream instead (§6.1), once: a namespace the subscription already
    /// heard of is not sent again. The announcement is accepted at once, as
    /// no response follows. While the SUBSCRIBE_NAMESPACE is unanswered, the
    /// NAMESPACE is held and sent after its REQUEST_OK (§10.18). `None` when
    /// the peer has no SUBSCRIBE_NAMESPACE for it, so it goes as
    /// PUBLISH_NAMESPACE.
    pub(super) async fn advertise_namespace(
        &self,
        request_id: RequestId,
        namespace: &[String],
    ) -> Result<Option<PendingResponse>, RequestFailure> {
        let _namespace_writes = self.namespace_writes.lock().await;
        let Some((subscription_request_id, stream, prefix_len)) =
            self.namespace_subscription(namespace)
        else {
            return Ok(None);
        };
        let accepted = PendingResponse::resolved(ResponseMessage::PublishNamespaceOk(request_id));
        if self.requests().advertised.get(namespace) == Some(&subscription_request_id) {
            return Ok(Some(accepted));
        }
        if let Some(held_namespaces) = Self::held_namespaces(&mut self.requests(), namespace) {
            held_namespaces.insert(namespace.to_vec());
            return Ok(Some(accepted));
        }
        let message = messages::encode_namespace(messages::NAMESPACE, &namespace[prefix_len..])
            .map_err(|_| RequestFailure::ProtocolViolation("namespace could not be encoded"))?;
        stream.sender.send(&message).await?;
        self.requests()
            .advertised
            .insert(namespace.to_vec(), subscription_request_id);
        Ok(Some(accepted))
    }

    /// §10.9.2: the peer's SUBSCRIBE_NAMESPACE or SUBSCRIBE_TRACKS
    /// `request_id`, of `kind`, moves to `prefix` and is answered with
    /// REQUEST_OK on `sender`. A namespace announced under the old prefix that
    /// the new one leaves out is forgotten, as no NAMESPACE_DONE could name it.
    /// Returns the subscription's new kind.
    pub(super) async fn move_namespace_subscription(
        &self,
        request_id: RequestId,
        kind: &RequestStreamKind,
        prefix: Vec<String>,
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
