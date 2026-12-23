use tracing::Span;

use crate::modules::session::handler::subscribe_update::SubscribeUpdateHandler;

pub(super) enum SubscriptionRequest {
    Update(Box<dyn SubscribeUpdateHandler>, Span),
    Unsubscribe { request_id: u64, span: Span },
}

impl SubscriptionRequest {
    pub(super) fn subscription_request_id(&self) -> u64 {
        match self {
            Self::Update(handler, _) => handler.subscription_request_id(),
            Self::Unsubscribe { request_id, .. } => *request_id,
        }
    }
}

#[derive(Default)]
pub(super) struct HeldSubscriptionRequests {
    requests: Vec<SubscriptionRequest>,
}

impl HeldSubscriptionRequests {
    pub(super) fn holds(&self, request_id: u64) -> bool {
        self.requests
            .iter()
            .any(|request| request.subscription_request_id() == request_id)
    }

    pub(super) fn hold(&mut self, request: SubscriptionRequest) {
        self.requests.push(request);
    }

    pub(super) fn take_all(&mut self) -> Vec<SubscriptionRequest> {
        std::mem::take(&mut self.requests)
    }
}
