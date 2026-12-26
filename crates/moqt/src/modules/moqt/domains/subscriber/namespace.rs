use crate::modules::moqt::control_plane::options::SubscribeTracksOption;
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
            connection::{Connection, LogicalId},
            request_failure::record_outcome,
            session_context::CarriedRequests,
        },
        version::{OutgoingRequest, PendingResponse, RequestIdReservation, Version},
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

    /// Sends a draft-18 SUBSCRIBE_TRACKS asking for `option` (draft-23
    /// §3.6.2) and returns its session-wide Request ID, which each PUBLISH it
    /// leads to names in `PublishHandler::subscribe_tracks_id` on draft-23,
    /// also after a session that follows GOAWAY sent it again. Such a move
    /// sends identical ones once, and PUBLISHes then name the latest. A move
    /// that drops it, as its Range Filters are not taken, gives a
    /// `PublishDone` event with this ID. Draft-14 sends
    /// SUBSCRIBE_NAMESPACE without the option. Withdraw it with
    /// `unsubscribe_namespace`.
    #[tracing::instrument(
        level = "info",
        name = "moqt.subscriber.subscribe_tracks",
        skip_all,
        fields(
            track_namespace_prefix = %namespace,
            request_id = tracing::field::Empty,
            outcome = tracing::field::Empty,
        )
    )]
    pub async fn subscribe_tracks(
        &self,
        namespace: TrackNamespace,
        option: SubscribeTracksOption,
    ) -> Result<u64, RequestFailure> {
        record_outcome(
            self.subscribe_namespace_request(namespace, NamespaceInterest::Tracks, option)
                .await,
        )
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
        let results = futures::future::join_all(requests.iter().map(|&request| {
            self.subscribe_namespace_request(
                namespace.clone(),
                request,
                SubscribeTracksOption::default(),
            )
        }))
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
        option: SubscribeTracksOption,
    ) -> Result<u64, RequestFailure> {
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
            let namespace_writes = self.session.namespace_writes.lock().await;
            if let Some(carried) = &carried {
                carried.update(|carried| {
                    carried
                        .namespaces
                        .insert(logical_id, (namespace.clone(), interest, option.clone()));
                });
            }
            match send_subscribe_namespace_request(
                &connection,
                reservation,
                &namespace,
                interest,
                &option,
            )
            .await
            {
                Ok(pending) => break (connection, request_id, pending),
                Err(error) => {
                    if let Some(carried) = &carried {
                        carried.update(|carried| {
                            carried.namespaces.remove(&logical_id);
                        });
                    }
                    drop(namespace_writes);
                    self.session
                        .resend_after(carried, &connection, error)
                        .await?
                }
            }
        };
        tracing::Span::current().record("request_id", request_id);
        let logical_id = connection.logical_request_id(request_id);
        match subscribe_namespace_ok(request_id, &namespace, pending).await {
            Ok(()) => Ok(logical_id.get()),
            Err(error) if self.session.moved_after_loss(&connection, &error).await => {
                Ok(logical_id.get())
            }
            Err(error) => {
                let withdrawn = self
                    .forget_and_withdraw(&namespace, |carried, live| {
                        let Some(carried) = carried else {
                            return Vec::new();
                        };
                        carried.namespaces.remove(&logical_id);
                        namespace_withdrawals(live, &namespace, interest, Some(carried))
                    })
                    .await;
                if let Err(error) = withdrawn {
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
        self.forget_and_withdraw(&namespace, |carried, live| {
            if let Some(carried) = carried {
                carried
                    .namespaces
                    .retain(|_, (carried, ..)| *carried != namespace);
            }
            live.into_iter()
                .map(|connection| (connection, NamespaceInterest::NamespacesAndTracks))
                .collect()
        })
        .await
    }

    async fn withdraw_namespace_request(
        &self,
        namespace: &TrackNamespace,
        interest: NamespaceInterest,
    ) -> anyhow::Result<()> {
        self.forget_and_withdraw(namespace, |carried, live| {
            let carried = carried.map(|carried| {
                carried
                    .namespaces
                    .retain(|_, (carried, carried_interest, _)| {
                        !(carried == namespace && *carried_interest == interest)
                    });
                &*carried
            });
            namespace_withdrawals(live, namespace, interest, carried)
        })
        .await
        .map(drop)
    }

    /// Withdraws the abandoned SUBSCRIBE_NAMESPACE `request_id` that the peer
    /// accepted late on `connection`, unless a carried record still keeps
    /// that wire subscription: draft-14 withdraws by prefix alone.
    pub(crate) async fn withdraw_late_subscribe_namespace(
        &self,
        connection: &Arc<Connection>,
        request_id: RequestId,
        namespace: &TrackNamespace,
    ) -> anyhow::Result<()> {
        let logical_id = connection.logical_request_id(request_id);
        self.forget_and_withdraw(namespace, |carried, _| {
            let carried = carried.map(|carried| {
                carried.namespaces.remove(&logical_id);
                &*carried
            });
            namespace_withdrawals(
                vec![connection.clone()],
                namespace,
                NamespaceInterest::NamespacesAndTracks,
                carried,
            )
        })
        .await
        .map(drop)
    }

    /// Removes namespace records with `forget`, which returns the live
    /// connections and wire interests to withdraw `namespace` from, and
    /// writes those UNSUBSCRIBE_NAMESPACEs before any SUBSCRIBE_NAMESPACE
    /// recorded after the decision. Waits for the peers' side of them after
    /// that. Returns the Request IDs of the PUBLISH_NAMESPACEs the withdrawal
    /// ended.
    async fn forget_and_withdraw(
        &self,
        namespace: &TrackNamespace,
        forget: impl FnOnce(
            Option<&mut CarriedRequests>,
            Vec<Arc<Connection>>,
        ) -> Vec<(Arc<Connection>, NamespaceInterest)>,
    ) -> anyhow::Result<Vec<RequestId>> {
        let carried = self.session.read_carried().await;
        let namespace_writes = self.session.namespace_writes.lock().await;
        let live = self.session.live_connections();
        let withdrawals = match &carried {
            Some(carried) => carried.update(|carried| forget(Some(carried), live)),
            None => forget(None, live),
        };
        #[cfg(test)]
        self.session
            .namespace_withdraw_steps
            .before(NamespaceWithdrawStep::Write)
            .await;
        let mut written = Vec::new();
        let mut failure = None;
        for (connection, interest) in withdrawals {
            match connection
                .control
                .unsubscribe_namespace(namespace.clone(), interest)
                .await
            {
                Ok(pending) => written.push(pending),
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        drop(namespace_writes);
        drop(carried);
        let mut ended = Vec::new();
        for pending in written {
            ended.extend(pending.ended().await);
        }
        match failure {
            Some(error) => Err(error.into()),
            None => Ok(ended),
        }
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
        .any(|(carried_namespace, carried_interest, _)| {
            carried_namespace == namespace
                && match connection.control.version() {
                    Version::Draft14 => true,
                    Version::Draft18 | Version::Draft23 => {
                        (wire_interest.includes_namespaces()
                            && carried_interest.includes_namespaces())
                            || (wire_interest.includes_tracks()
                                && carried_interest.includes_tracks())
                    }
                }
        })
}

/// Sends the carried subscription `logical_id` again on `connection`.
pub(crate) async fn send_subscribe_namespace(
    connection: &Arc<Connection>,
    logical_id: LogicalId,
    namespace: TrackNamespace,
    interest: NamespaceInterest,
    option: &SubscribeTracksOption,
) -> Result<(), RequestFailure> {
    let reservation = connection.reserve_request_id().await?;
    let request_id = reservation.request_id();
    // Before the write: a PUBLISH naming the request can overtake its answer.
    connection.carry(logical_id, request_id);
    let pending =
        send_subscribe_namespace_request(connection, reservation, &namespace, interest, option)
            .await?;
    subscribe_namespace_ok(request_id, &namespace, pending).await
}

async fn send_subscribe_namespace_request(
    connection: &Arc<Connection>,
    reservation: RequestIdReservation<'_>,
    namespace: &TrackNamespace,
    interest: NamespaceInterest,
    option: &SubscribeTracksOption,
) -> Result<PendingResponse, RequestFailure> {
    let request_id = reservation.request_id();
    let message = SubscribeNamespace {
        trace_context: current_trace_context(&connection.control),
        ..SubscribeNamespace::new(request_id, namespace.clone(), vec![])
    };
    let request = match interest {
        NamespaceInterest::Tracks => OutgoingRequest::SubscribeTracks(message, option.clone()),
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
) -> Result<(), RequestFailure> {
    let response = pending.response().await?.accept();
    match response {
        ResponseMessage::SubscribeNameSpaceOk => {
            tracing::info!(
                request_id,
                track_namespace_prefix = %namespace,
                "SUBSCRIBE_NAMESPACE_OK received"
            );
            Ok(())
        }
        ResponseMessage::SubscribeNameSpaceError(rejection) => {
            tracing::info!(
                request_id = rejection.request_id,
                track_namespace_prefix = %namespace,
                error_code = ?rejection.code,
                error_reason = %rejection.reason,
                "SUBSCRIBE_NAMESPACE_ERROR received"
            );
            Err(rejection.into())
        }
        _ => Err(RequestFailure::mismatched_response()),
    }
}
