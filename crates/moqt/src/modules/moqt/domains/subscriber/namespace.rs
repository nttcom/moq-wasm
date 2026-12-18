use crate::modules::moqt::names::TrackNamespace;
use crate::modules::telemetry::current_trace_context;
#[cfg(test)]
use crate::modules::test_support::namespace_withdraw_steps::NamespaceWithdrawStep;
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
            connection::Connection, request_failure::record_outcome,
            session_context::CarriedRequests,
        },
        version::{Notification, OutgoingRequest, PendingResponse, RequestIdReservation, Version},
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
            let reservation = match connection.reserve_request_id().await {
                Ok(reservation) => reservation,
                Err(error) => {
                    self.session
                        .resend_after(carried, &connection, error)
                        .await?;
                    continue;
                }
            };
            let request_id = reservation.request_id();
            let logical_id = connection.logical_request_id(request_id);
            if let Some(carried) = &carried {
                carried.update(|carried| {
                    carried
                        .namespaces
                        .insert(logical_id, (namespace.clone(), interest));
                });
            }
            match send_subscribe_namespace_request(&connection, reservation, &namespace, interest)
                .await
            {
                Ok(pending) => break (connection, request_id, pending),
                Err(error) => {
                    if let Some(carried) = &carried {
                        carried.update(|carried| {
                            carried.namespaces.remove(&logical_id);
                        });
                    }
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
                let withdrawals = if let Some(carried) = self.session.read_carried().await {
                    let logical_id = connection.logical_request_id(request_id);
                    let live = self.session.live_connections();
                    carried.update(|carried| {
                        carried.namespaces.remove(&logical_id);
                        namespace_withdrawals(live, &namespace, interest, Some(carried))
                    })
                } else {
                    Vec::new()
                };
                #[cfg(test)]
                self.session
                    .namespace_withdraw_steps
                    .before(NamespaceWithdrawStep::Write)
                    .await;
                if let Err(error) = self
                    .send_unsubscribe_namespace(withdrawals, &namespace)
                    .await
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
        #[cfg(test)]
        self.session
            .namespace_withdraw_steps
            .before(NamespaceWithdrawStep::Write)
            .await;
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
        let withdrawals = if let Some(carried) = self.session.read_carried().await {
            let live = self.session.live_connections();
            carried.update(|carried| {
                carried.namespaces.retain(|_, (carried, carried_interest)| {
                    !(carried == namespace && *carried_interest == interest)
                });
                namespace_withdrawals(live, namespace, interest, Some(carried))
            })
        } else {
            namespace_withdrawals(self.session.live_connections(), namespace, interest, None)
        };
        self.send_unsubscribe_namespace(withdrawals, namespace)
            .await
    }

    async fn send_unsubscribe_namespace(
        &self,
        withdrawals: Vec<(Arc<Connection>, NamespaceInterest)>,
        namespace: &TrackNamespace,
    ) -> anyhow::Result<()> {
        for (connection, interest) in withdrawals {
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

/// The live connections and wire interests from which a subscription for
/// `namespace` must be withdrawn after its record was removed: a live
/// connection keeps its wire subscription when a carried record still covers
/// it, by namespace alone on draft-14 or by namespace and kind on draft-18.
fn namespace_withdrawals(
    live: Vec<Arc<Connection>>,
    namespace: &TrackNamespace,
    interest: NamespaceInterest,
    carried: Option<&CarriedRequests>,
) -> Vec<(Arc<Connection>, NamespaceInterest)> {
    let mut withdrawals = Vec::new();
    for connection in live {
        for wire_interest in connection.control.namespace_requests(interest) {
            let kept = carried.is_some_and(|carried| {
                keeps_wire_subscription(&connection, namespace, wire_interest, carried)
            });
            if !kept {
                withdrawals.push((connection.clone(), wire_interest));
            }
        }
    }
    withdrawals
}

fn keeps_wire_subscription(
    connection: &Connection,
    namespace: &TrackNamespace,
    wire_interest: NamespaceInterest,
    carried: &CarriedRequests,
) -> bool {
    carried
        .namespaces
        .values()
        .any(|(carried_namespace, carried_interest)| {
            carried_namespace == namespace
                && match connection.control.version() {
                    Version::Draft14 => true,
                    Version::Draft18 => {
                        (wire_interest.includes_namespaces()
                            && carried_interest.includes_namespaces())
                            || (wire_interest.includes_tracks()
                                && carried_interest.includes_tracks())
                    }
                }
        })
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
    let pending =
        send_subscribe_namespace_request(connection, reservation, namespace, interest).await?;
    Ok((request_id, pending))
}

async fn send_subscribe_namespace_request(
    connection: &Arc<Connection>,
    reservation: RequestIdReservation<'_>,
    namespace: &TrackNamespace,
    interest: NamespaceInterest,
) -> Result<PendingResponse, RequestFailure> {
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
    connection.send_request(reservation, request).await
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
