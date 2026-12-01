use std::sync::Arc;

use moqt::publish::PublishDoneCode;
use tokio::sync::{mpsc, oneshot, watch};

use crate::modules::{
    data_plane::{PUBLISH_DONE_GRACE_PERIOD, cache::track_cache::TrackCache},
    domain::{
        delivery_control::DeliveryControl, delivery_stats::DeliveryStats,
        publish_done_reason::PublishDoneReason, runner_signals::DownstreamRunnerSignals,
        session_id::SessionId, track_key::TrackKey,
    },
    session::{publisher::Publisher, subscription::DownstreamSubscription},
};

use super::{
    group_sender::{GroupSender, subscriber_left_reason},
    preemptible_streams::PreemptibleStreams,
    scheduler::{EgressScheduler, SchedulerExit},
};

pub(crate) enum RunnerExit {
    /// The runner ended its subscription and sent PUBLISH_DONE: it delivered
    /// the whole range, or the subscriber's draft cannot carry an object's
    /// location. Its registration is still to be removed.
    SubscriptionEnded,
    /// The registration was removed, or the track ended delivery.
    Stopped,
}

/// The session a runner delivers to, and the subscription it delivers.
#[derive(Clone)]
pub(crate) struct Downstream {
    pub(crate) session_id: SessionId,
    pub(crate) publisher: Arc<dyn Publisher>,
    /// Shared by every subscription of the session.
    pub(crate) preemptible_streams: Arc<PreemptibleStreams>,
    pub(crate) subscription: DownstreamSubscription,
}

/// What ended the runner's wait first.
enum FirstEnd {
    /// The consumer's stop signal: the reason to send as PUBLISH_DONE, or
    /// `None` when the consumer was dropped.
    Stopped(Option<PublishDoneReason>),
    /// Like `Stopped`, before the delivery ran.
    StoppedBeforeStart(Option<PublishDoneReason>),
    Delivered(Option<PublishDoneReason>),
}

pub(crate) struct EgressRunner {
    stop_receiver: oneshot::Receiver<PublishDoneReason>,
    delivery: Delivery,
}

struct Delivery {
    track_key: TrackKey,
    cache: Arc<TrackCache>,
    downstream: Downstream,
    ready_sender: oneshot::Sender<anyhow::Result<()>>,
    largest_location: Option<moqt::object::Location>,
    delivery_control_receiver: watch::Receiver<DeliveryControl>,
    delivery_stats: Arc<DeliveryStats>,
}

impl EgressRunner {
    pub(crate) fn new(
        track_key: TrackKey,
        cache: Arc<TrackCache>,
        downstream: Downstream,
        ready_sender: oneshot::Sender<anyhow::Result<()>>,
        largest_location: Option<moqt::object::Location>,
        signals: DownstreamRunnerSignals,
    ) -> Self {
        let DownstreamRunnerSignals {
            stop_receiver,
            delivery_control_receiver,
            delivery_stats,
        } = signals;
        Self {
            stop_receiver,
            delivery: Delivery {
                track_key,
                cache,
                downstream,
                ready_sender,
                largest_location,
                delivery_control_receiver,
                delivery_stats,
            },
        }
    }

    pub(crate) async fn run(self, subscribe_ok_receiver: oneshot::Receiver<()>) -> RunnerExit {
        let Self {
            mut stop_receiver,
            delivery,
        } = self;
        let track_key = delivery.track_key.clone();
        let downstream = delivery.downstream.clone();
        let delivery_stats = delivery.delivery_stats.clone();

        // The delivery ends within the block, closing or resetting every
        // stream it opened before PUBLISH_DONE counts them.
        let (reason, exit) = {
            let upstream_end_sender = watch::Sender::new(false);
            let mut delivery = std::pin::pin!(delivery.run(upstream_end_sender.subscribe()));
            let first = match stop_receiver.try_recv() {
                Err(oneshot::error::TryRecvError::Empty) => tokio::select! {
                    biased;
                    stop = &mut stop_receiver => FirstEnd::Stopped(stop.ok()),
                    reason = &mut delivery => FirstEnd::Delivered(reason),
                },
                stop => FirstEnd::StoppedBeforeStart(stop.ok()),
            };
            match first {
                // Never ready, so the subscription is refused instead.
                FirstEnd::StoppedBeforeStart(reason) => {
                    tracing::debug!(
                        "downstream subscription ended before its egress runner started"
                    );
                    (reason, RunnerExit::Stopped)
                }
                FirstEnd::Stopped(None) => {
                    tracing::debug!("downstream subscription removed; egress runner stopped");
                    (None, RunnerExit::Stopped)
                }
                // The relay ends a subscription with UPDATE_FAILED while its
                // upstream is live; every other reason means the upstream ended.
                FirstEnd::Stopped(Some(end))
                    if end.status_code == PublishDoneCode::UpdateFailed =>
                {
                    tracing::debug!("downstream subscription ended; egress runner stopped");
                    (Some(end), RunnerExit::Stopped)
                }
                FirstEnd::Stopped(Some(end)) => {
                    tracing::debug!("upstream ended; delivering the cached objects");
                    upstream_end_sender.send_replace(true);
                    let delivered =
                        tokio::time::timeout(PUBLISH_DONE_GRACE_PERIOD, &mut delivery).await;
                    if delivered.is_err() {
                        tracing::debug!("cached objects not delivered within the grace period");
                    }
                    // A delivery that ends the subscription itself says why.
                    (
                        Some(delivered.ok().flatten().unwrap_or(end)),
                        RunnerExit::Stopped,
                    )
                }
                FirstEnd::Delivered(reason) => {
                    let exit = match reason.as_ref().map(|reason| reason.status_code) {
                        Some(PublishDoneCode::SubscriptionEnded) => {
                            tracing::info!("downstream subscription reached its End Group");
                            RunnerExit::SubscriptionEnded
                        }
                        // Only `Unencodable::refuse` ends a delivery with INTERNAL_ERROR.
                        Some(PublishDoneCode::InternalError) => RunnerExit::SubscriptionEnded,
                        _ => RunnerExit::Stopped,
                    };
                    (reason, exit)
                }
            }
        };
        // PUBLISH_DONE must follow the SUBSCRIBE_OK the subscriber's session worker sends; a
        // subscription that never got one is answered with SUBSCRIBE_ERROR instead.
        if let Some(reason) = reason
            && subscribe_ok_receiver.await.is_ok()
        {
            Self::send_publish_done(
                downstream.publisher.as_ref(),
                &track_key,
                &downstream.subscription,
                reason,
                delivery_stats.stream_count(),
            )
            .await;
        }
        exit
    }

    fn malformed(track_key: &TrackKey) -> PublishDoneReason {
        tracing::warn!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, "malformed track detected; terminating downstream subscription");
        PublishDoneReason::malformed_track()
    }

    async fn send_publish_done(
        publisher: &dyn Publisher,
        track_key: &TrackKey,
        subscription: &DownstreamSubscription,
        reason: PublishDoneReason,
        stream_count: u64,
    ) {
        if let Err(error) = publisher
            .send_publish_done(
                subscription,
                reason.status_code,
                stream_count,
                reason.error_reason,
            )
            .await
        {
            // A subscriber whose connection closed before its runner was stopped is routine.
            if subscriber_left_reason(&error).is_some() {
                tracing::debug!(%error, "subscriber left before PUBLISH_DONE");
                return;
            }
            tracing::error!(
                ?error,
                track_namespace = %track_key.track_namespace, track_name = %track_key.track_name,
                request_id = subscription.request_id(),
                "failed to send PUBLISH_DONE"
            );
        }
    }
}

impl Delivery {
    /// Once `upstream_end_receiver` turns true, ends after delivering every
    /// cached object of the range.
    async fn run(self, upstream_end_receiver: watch::Receiver<bool>) -> Option<PublishDoneReason> {
        let Self {
            track_key,
            cache,
            downstream,
            ready_sender,
            largest_location,
            delivery_control_receiver,
            delivery_stats,
        } = self;

        if cache.is_malformed() {
            let _ = ready_sender.send(Ok(()));
            return Some(EgressRunner::malformed(&track_key));
        }

        let (sender, receiver) = mpsc::channel(64);
        let (subscription_end_sender, mut subscription_end_receiver) = mpsc::channel(1);
        let group_order = downstream.subscription.group_order();
        let scheduler = EgressScheduler::new(
            cache.clone(),
            group_order,
            sender,
            largest_location,
            delivery_control_receiver.clone(),
            upstream_end_receiver,
        );
        let group_sender = GroupSender::new(
            track_key.clone(),
            cache.clone(),
            downstream,
            receiver,
            delivery_stats,
            delivery_control_receiver,
            subscription_end_sender,
        );

        tokio::select! {
            // Drops the send tasks without draining their streams: the task that
            // asked already reset its own.
            Some(reason) = subscription_end_receiver.recv() => Some(reason),
            (exit, ()) = async { tokio::join!(scheduler.run(ready_sender), group_sender.run()) } => {
                // The scheduler dropping its task sender lets the group sender
                // finish only after every stream it opened has been closed or
                // reset (draft-14 §9.12).
                match exit {
                    SchedulerExit::EndGroupReached => Some(PublishDoneReason::subscription_ended()),
                    SchedulerExit::OpenEventsClosed | SchedulerExit::UpstreamEnded => None,
                }
            }
            _ = cache.malformed_track_detected() => Some(EgressRunner::malformed(&track_key)),
        }
    }
}
