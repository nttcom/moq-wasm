use std::sync::Arc;

use moqt::publish::PublishDoneCode;
use tokio::sync::{mpsc, oneshot, watch};

use crate::modules::{
    data_plane::{PUBLISH_DONE_GRACE_PERIOD, cache::track_cache::TrackCache},
    domain::{
        delivery_control::DeliveryControl, delivery_stats::DeliveryStats,
        ending_subscription::EndingSubscriptionGuard, publish_done_reason::PublishDoneReason,
        runner_signals::DownstreamRunnerSignals, session_id::SessionId, session_peer::SessionPeer,
        track_key::TrackKey,
    },
    session::{publisher::Publisher, subscription::DownstreamSubscription},
};

use super::{
    group_sender::{DeliverySignals, GroupSender, subscriber_left_reason},
    preemptible_streams::PreemptibleStreams,
    scheduler::{EgressScheduler, SchedulerExit},
    sending_bytes::SendingBytes,
};

pub(crate) enum RunnerExit {
    SubscriptionEnded,
    Stopped,
}

#[derive(Clone)]
pub(crate) struct Downstream {
    pub(crate) session_id: SessionId,
    pub(crate) peer: SessionPeer,
    pub(crate) publisher: Arc<dyn Publisher>,
    pub(crate) preemptible_streams: Arc<PreemptibleStreams>,
    pub(crate) sending_bytes: Arc<SendingBytes>,
    pub(crate) subscription: DownstreamSubscription,
}

enum FirstEnd {
    Stopped(Option<PublishDoneReason>),
    StoppedBeforeStart(Option<PublishDoneReason>),
    Delivered(DeliveryEnd),
}

enum DeliveryEnd {
    /// The relay ended the subscription itself, so the directory still
    /// holds its `Consumer`.
    SubscriptionEnded(PublishDoneReason),
    /// `MalformedTrackCleanup` removes the track and its consumers.
    TrackMalformed(PublishDoneReason),
    Drained,
}

impl DeliveryEnd {
    fn reason(self) -> Option<PublishDoneReason> {
        match self {
            Self::SubscriptionEnded(reason) | Self::TrackMalformed(reason) => Some(reason),
            Self::Drained => None,
        }
    }
}

pub(crate) struct EgressRunner {
    stop_receiver: oneshot::Receiver<PublishDoneReason>,
    delivery: Delivery,
    ending_subscription: oneshot::Receiver<EndingSubscriptionGuard>,
}

struct Delivery {
    track_key: TrackKey,
    cache: Arc<TrackCache>,
    downstream: Downstream,
    ready_sender: oneshot::Sender<()>,
    delivery_control_receiver: watch::Receiver<DeliveryControl>,
    delivery_stats: Arc<DeliveryStats>,
}

impl EgressRunner {
    pub(crate) fn new(
        track_key: TrackKey,
        cache: Arc<TrackCache>,
        downstream: Downstream,
        ready_sender: oneshot::Sender<()>,
        signals: DownstreamRunnerSignals,
    ) -> Self {
        let DownstreamRunnerSignals {
            stop_receiver,
            delivery_control_receiver,
            delivery_stats,
            ending_subscription,
        } = signals;
        Self {
            stop_receiver,
            ending_subscription,
            delivery: Delivery {
                track_key,
                cache,
                downstream,
                ready_sender,
                delivery_control_receiver,
                delivery_stats,
            },
        }
    }

    pub(crate) async fn run(self, subscribe_ok_receiver: oneshot::Receiver<()>) -> RunnerExit {
        let Self {
            mut stop_receiver,
            delivery,
            ending_subscription,
        } = self;
        let track_key = delivery.track_key.clone();
        let downstream = delivery.downstream.clone();
        let delivery_stats = delivery.delivery_stats.clone();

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
                    let reason = delivered.ok().and_then(DeliveryEnd::reason);
                    (Some(reason.unwrap_or(end)), RunnerExit::Stopped)
                }
                FirstEnd::Delivered(DeliveryEnd::SubscriptionEnded(reason)) => {
                    (Some(reason), RunnerExit::SubscriptionEnded)
                }
                FirstEnd::Delivered(end) => (end.reason(), RunnerExit::Stopped),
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
        drop(ending_subscription);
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
    async fn run(self, upstream_end_receiver: watch::Receiver<bool>) -> DeliveryEnd {
        let Self {
            track_key,
            cache,
            downstream,
            ready_sender,
            delivery_control_receiver,
            delivery_stats,
        } = self;

        if cache.is_malformed() {
            let _ = ready_sender.send(());
            return DeliveryEnd::TrackMalformed(EgressRunner::malformed(&track_key));
        }

        let (sender, receiver) = mpsc::channel(64);
        let (subscription_end_sender, mut subscription_end_receiver) = mpsc::channel(1);
        let group_order = downstream.subscription.group_order();
        let scheduler = EgressScheduler::new(
            cache.clone(),
            group_order,
            sender,
            delivery_control_receiver.clone(),
            upstream_end_receiver.clone(),
        );
        let group_sender = GroupSender::new(
            track_key.clone(),
            cache.clone(),
            downstream,
            receiver,
            delivery_stats,
            DeliverySignals {
                delivery_control_receiver,
                upstream_end_receiver,
            },
            subscription_end_sender,
        );

        tokio::select! {
            Some(reason) = subscription_end_receiver.recv() => DeliveryEnd::SubscriptionEnded(reason),
            (exit, ()) = async { tokio::join!(scheduler.run(ready_sender), group_sender.run()) } => {
                // The scheduler dropping its task sender lets the group sender
                // finish only after every stream it opened has been closed or
                // reset (draft-14 §9.12).
                match exit {
                    SchedulerExit::EndGroupReached => {
                        tracing::info!("downstream subscription reached its End Group");
                        DeliveryEnd::SubscriptionEnded(PublishDoneReason::subscription_ended())
                    }
                    SchedulerExit::OpenEventsClosed | SchedulerExit::UpstreamEnded => DeliveryEnd::Drained,
                }
            }
            _ = cache.malformed_track_detected() => DeliveryEnd::TrackMalformed(EgressRunner::malformed(&track_key)),
        }
    }
}
