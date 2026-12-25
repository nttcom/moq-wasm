use std::sync::Arc;

use tokio::sync::{oneshot, watch};

use crate::modules::domain::{
    delivery_control::DeliveryControl, delivery_stats::DeliveryStats,
    ending_subscription::EndingSubscriptionGuard, publish_done_reason::PublishDoneReason,
};

pub(crate) struct DownstreamRunnerSignals {
    pub(crate) stop_receiver: oneshot::Receiver<PublishDoneReason>,
    pub(crate) delivery_control_receiver: watch::Receiver<DeliveryControl>,
    pub(crate) delivery_stats: Arc<DeliveryStats>,
    pub(crate) ending_subscription: oneshot::Receiver<EndingSubscriptionGuard>,
}
