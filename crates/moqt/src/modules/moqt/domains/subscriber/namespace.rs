//! SUBSCRIBE_NAMESPACE and SUBSCRIBE_TRACKS, and their withdrawal.

use crate::modules::telemetry::current_trace_context;
use std::sync::Arc;

use crate::{
    RequestFailure,
    modules::moqt::{
        control_plane::{
            control_messages::messages::subscribe_namespace::SubscribeNamespace,
            enums::{RequestId, ResponseMessage},
            namespace_interest::NamespaceInterest,
        },
        domains::{
            connection::{Connection, logical_id},
            namespace_tuple,
            request_failure::record_outcome,
        },
        version::{Notification, OutgoingRequest, PendingResponse},
    },
};

use super::Subscriber;

impl Subscriber {
    /// Asks the peer for the namespaces and/or tracks under `namespace`, as
    /// `interest` says. On draft-18 `NamespacesAndTracks` takes both
    /// SUBSCRIBE_NAMESPACE and SUBSCRIBE_TRACKS (§6.1): when either fails,
    /// the other is withdrawn and the failure returned.
    #[tracing::instrument(
        level = "info",
        name = "moqt.subscriber.subscribe_namespace",
        skip_all,
        fields(
            track_namespace_prefix = %namespace,
            interest = ?interest,
            request_id = tracing::field::Empty,
            outcome = tracing::field::Empty,
        )
    )]
    pub async fn subscribe_namespace(
        &self,
        namespace: String,
        interest: NamespaceInterest,
    ) -> Result<(), RequestFailure> {
        let result = self.subscribe_namespace_answered(namespace, interest).await;
        record_outcome(&result);
        result
    }

    /// Sends the requests `interest` takes on the current connection's draft
    /// and waits for all of them; when one fails, those accepted are
    /// withdrawn.
    async fn subscribe_namespace_answered(
        &self,
        namespace: String,
        interest: NamespaceInterest,
    ) -> Result<(), RequestFailure> {
        let requests = self
            .session
            .connection()
            .control
            .namespace_requests(interest);
        let results = futures::future::join_all(
            requests
                .iter()
                .map(|&request| self.subscribe_namespace_request(namespace.clone(), request)),
        )
        .await;
        let (accepted, failed): (Vec<_>, Vec<_>) = requests
            .into_iter()
            .zip(results)
            .partition(|(_, result)| result.is_ok());
        let Some((_, Err(failure))) = failed.into_iter().next() else {
            return Ok(());
        };
        for (request, _) in accepted {
            if let Err(error) = self.withdraw_namespace_request(&namespace, request).await {
                tracing::debug!(%error, ?request, "could not withdraw a namespace subscription");
            }
        }
        Err(failure)
    }

    async fn subscribe_namespace_request(
        &self,
        namespace: String,
        interest: NamespaceInterest,
    ) -> Result<(), RequestFailure> {
        let (connection, request_id, pending) = loop {
            let carried = self.session.read_carried().await;
            let connection = self.session.connection();
            match begin_subscribe_namespace(&connection, &namespace, interest).await {
                Ok((request_id, pending)) => {
                    // Recorded under the lock it was sent with, before its answer: a
                    // migration sends it again, and an UNSUBSCRIBE_NAMESPACE sent
                    // meanwhile removes it.
                    if let Some(carried) = &carried {
                        let request_id = logical_id(connection.generation, request_id);
                        carried.update(|carried| {
                            carried
                                .namespaces
                                .insert(request_id, (namespace.clone(), interest))
                        });
                    }
                    break (connection, request_id, pending);
                }
                Err(error) => {
                    self.session
                        .resend_after(carried, &connection, error)
                        .await?
                }
            }
        };
        tracing::Span::current().record("request_id", request_id);
        match subscribe_namespace_ok(request_id, &namespace, pending).await {
            Ok(_) => Ok(()),
            // A migration sends it again if it is still carried, and the
            // migration fails unless the new connection accepts it.
            Err(error) if self.session.moved_after_loss(&connection, &error).await => Ok(()),
            Err(error) => {
                if let Some(carried) = self.session.read_carried().await {
                    let request_id = logical_id(connection.generation, request_id);
                    carried.update(|carried| carried.namespaces.remove(&request_id));
                }
                Err(error)
            }
        }
    }

    /// Withdraws every namespace subscription for `namespace`, whatever its
    /// interest. Returns the Request IDs of the PUBLISH_NAMESPACEs this
    /// ended: on draft-18 those the subscription still announced (§10.18),
    /// each followed by a `PublishNamespaceDone` event unless the connection
    /// is lost; on draft-14 none, as announcements outlive it.
    #[tracing::instrument(
        level = "debug",
        name = "moqt.subscriber.unsubscribe_namespace",
        skip_all,
        fields(track_namespace_prefix = %namespace)
    )]
    pub async fn unsubscribe_namespace(&self, namespace: String) -> anyhow::Result<Vec<RequestId>> {
        if let Some(carried) = self.session.read_carried().await {
            carried.update(|carried| {
                carried
                    .namespaces
                    .retain(|_, (carried, _)| *carried != namespace)
            });
        }
        let vec_namespace = namespace_tuple(&namespace);
        let mut ended = Vec::new();
        for connection in self.session.live_connections() {
            ended.extend(
                connection
                    .control
                    .unsubscribe_namespace(
                        vec_namespace.clone(),
                        NamespaceInterest::NamespacesAndTracks,
                    )
                    .await?,
            );
        }
        Ok(ended)
    }

    /// Withdraws the namespace subscription `interest` for `namespace` that
    /// one of the requests of a `subscribe_namespace` made.
    async fn withdraw_namespace_request(
        &self,
        namespace: &str,
        interest: NamespaceInterest,
    ) -> anyhow::Result<()> {
        if let Some(carried) = self.session.read_carried().await {
            carried.update(|carried| {
                carried.namespaces.retain(|_, (carried, carried_interest)| {
                    !(carried == namespace && *carried_interest == interest)
                })
            });
        }
        let vec_namespace = namespace_tuple(namespace);
        for connection in self.session.live_connections() {
            connection
                .control
                .notify_end(Notification::UnsubscribeNamespace {
                    track_namespace_prefix: vec_namespace.clone(),
                    interest,
                })
                .await?;
        }
        Ok(())
    }
}

/// One namespace request, of an `interest` `ControlChannel::namespace_requests`
/// returned for `connection`.
pub(crate) async fn send_subscribe_namespace(
    connection: &Arc<Connection>,
    namespace: String,
    interest: NamespaceInterest,
) -> Result<RequestId, RequestFailure> {
    let (request_id, pending) = begin_subscribe_namespace(connection, &namespace, interest).await?;
    subscribe_namespace_ok(request_id, &namespace, pending).await
}

async fn begin_subscribe_namespace(
    connection: &Arc<Connection>,
    namespace: &str,
    interest: NamespaceInterest,
) -> Result<(RequestId, PendingResponse), RequestFailure> {
    let vec_namespace = namespace_tuple(namespace);
    let reservation = connection.control.reserve_request_id().await?;
    let request_id = reservation.request_id();
    let message = SubscribeNamespace {
        trace_context: current_trace_context(&connection.control),
        ..SubscribeNamespace::new(request_id, vec_namespace, vec![])
    };
    let request = match interest {
        NamespaceInterest::Tracks => OutgoingRequest::SubscribeTracks(message),
        NamespaceInterest::Namespaces | NamespaceInterest::NamespacesAndTracks => {
            OutgoingRequest::SubscribeNamespace(message)
        }
    };
    let pending = connection.send_request(reservation, request).await?;
    Ok((request_id, pending))
}

async fn subscribe_namespace_ok(
    request_id: RequestId,
    namespace: &str,
    pending: PendingResponse,
) -> Result<RequestId, RequestFailure> {
    let response = pending.response().await?.accept();
    match response {
        ResponseMessage::SubscribeNameSpaceOk(response_request_id) => {
            if request_id != response_request_id {
                Err(RequestFailure::ProtocolViolation(
                    "response for another request ID",
                ))
            } else {
                tracing::info!(
                    request_id,
                    track_namespace_prefix = %namespace,
                    "SUBSCRIBE_NAMESPACE_OK received"
                );
                Ok(request_id)
            }
        }
        ResponseMessage::SubscribeNameSpaceError(request_id, error_code, reason_phrase) => {
            tracing::info!(
                request_id,
                track_namespace_prefix = %namespace,
                ?error_code,
                %reason_phrase,
                "SUBSCRIBE_NAMESPACE_ERROR received"
            );
            Err(RequestFailure::Rejected {
                request_id,
                code: error_code,
                reason: reason_phrase,
            })
        }
        _ => Err(RequestFailure::ProtocolViolation(
            "response type does not match the request",
        )),
    }
}
