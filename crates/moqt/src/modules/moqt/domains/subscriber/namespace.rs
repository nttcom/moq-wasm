use crate::modules::moqt::names::TrackNamespace;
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
        domains::{connection::Connection, request_failure::record_outcome},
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
        namespace: TrackNamespace,
        interest: NamespaceInterest,
    ) -> Result<(), RequestFailure> {
        record_outcome(self.subscribe_namespace_answered(namespace, interest).await)
    }

    async fn subscribe_namespace_answered(
        &self,
        namespace: TrackNamespace,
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
        namespace: TrackNamespace,
        interest: NamespaceInterest,
    ) -> Result<(), RequestFailure> {
        let (connection, request_id, pending) = loop {
            let carried = self.session.read_carried().await;
            let connection = self.session.connection();
            match begin_subscribe_namespace(&connection, &namespace, interest).await {
                Ok((request_id, pending)) => {
                    if let Some(carried) = &carried {
                        let request_id = connection.logical_request_id(request_id);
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
            Err(error) if self.session.moved_after_loss(&connection, &error).await => Ok(()),
            Err(error) => {
                let withdraw = if let Some(carried) = self.session.read_carried().await {
                    let request_id = connection.logical_request_id(request_id);
                    let moved = self.session.connection().generation > connection.generation;
                    carried.update(|carried| {
                        carried.namespaces.remove(&request_id);
                        moved
                            && !carried
                                .namespaces
                                .values()
                                .any(|(carried, carried_interest)| {
                                    carried == &namespace && *carried_interest == interest
                                })
                    })
                } else {
                    false
                };
                if withdraw
                    && let Err(error) = self.send_unsubscribe_namespace(&namespace, interest).await
                {
                    tracing::debug!(
                        %error,
                        track_namespace_prefix = %namespace,
                        ?interest,
                        "could not withdraw a rejected namespace subscription"
                    );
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
    pub async fn unsubscribe_namespace(
        &self,
        namespace: TrackNamespace,
    ) -> anyhow::Result<Vec<RequestId>> {
        if let Some(carried) = self.session.read_carried().await {
            carried.update(|carried| {
                carried
                    .namespaces
                    .retain(|_, (carried, _)| *carried != namespace)
            });
        }
        let mut ended = Vec::new();
        for connection in self.session.live_connections() {
            ended.extend(
                connection
                    .control
                    .unsubscribe_namespace(
                        namespace.clone(),
                        NamespaceInterest::NamespacesAndTracks,
                    )
                    .await?,
            );
        }
        Ok(ended)
    }

    async fn withdraw_namespace_request(
        &self,
        namespace: &TrackNamespace,
        interest: NamespaceInterest,
    ) -> anyhow::Result<()> {
        if let Some(carried) = self.session.read_carried().await {
            carried.update(|carried| {
                carried.namespaces.retain(|_, (carried, carried_interest)| {
                    !(carried == namespace && *carried_interest == interest)
                })
            });
        }
        self.send_unsubscribe_namespace(namespace, interest).await
    }

    async fn send_unsubscribe_namespace(
        &self,
        namespace: &TrackNamespace,
        interest: NamespaceInterest,
    ) -> anyhow::Result<()> {
        for connection in self.session.live_connections() {
            connection
                .control
                .notify_end(Notification::UnsubscribeNamespace {
                    track_namespace_prefix: namespace.clone(),
                    interest,
                })
                .await?;
        }
        Ok(())
    }
}

pub(crate) async fn send_subscribe_namespace(
    connection: &Arc<Connection>,
    namespace: TrackNamespace,
    interest: NamespaceInterest,
) -> Result<RequestId, RequestFailure> {
    let (request_id, pending) = begin_subscribe_namespace(connection, &namespace, interest).await?;
    subscribe_namespace_ok(request_id, &namespace, pending).await
}

async fn begin_subscribe_namespace(
    connection: &Arc<Connection>,
    namespace: &TrackNamespace,
    interest: NamespaceInterest,
) -> Result<(RequestId, PendingResponse), RequestFailure> {
    let reservation = connection.reserve_request_id().await?;
    let request_id = reservation.request_id();
    let message = SubscribeNamespace {
        trace_context: current_trace_context(&connection.control),
        ..SubscribeNamespace::new(request_id, namespace.clone(), vec![])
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
    namespace: &TrackNamespace,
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
        ResponseMessage::SubscribeNameSpaceError(rejection) => {
            tracing::info!(
                request_id = rejection.request_id,
                track_namespace_prefix = %namespace,
                error_code = ?rejection.code,
                reason_phrase = %rejection.reason,
                "SUBSCRIBE_NAMESPACE_ERROR received"
            );
            Err(rejection.into())
        }
        _ => Err(RequestFailure::ProtocolViolation(
            "response type does not match the request",
        )),
    }
}
