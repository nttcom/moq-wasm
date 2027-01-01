use std::time::Duration;

use moqt::{
    object::Location,
    subscribe::{FilterType, UpdateAnswer},
};

pub(crate) trait SubscribeUpdateHandler: 'static + Send + Sync {
    fn request_id(&self) -> u64;
    fn subscription_request_id(&self) -> u64;
    fn subscriber_priority(&self) -> u8;
    fn forward(&self) -> bool;
    fn filter(&self) -> Option<FilterType>;
    /// `None` leaves the subscription's value unchanged.
    fn delivery_timeout(&self) -> Option<Duration>;
    fn new_group_request(&self) -> Option<u64>;
    fn may_widen(&self) -> bool;
    fn ok(&self, largest: Option<Location>) -> UpdateAnswer;
}

impl SubscribeUpdateHandler for moqt::subscribe::SubscribeUpdateHandler {
    fn request_id(&self) -> u64 {
        self.request_id()
    }

    fn subscription_request_id(&self) -> u64 {
        self.subscription_request_id()
    }

    fn subscriber_priority(&self) -> u8 {
        self.subscriber_priority()
    }

    fn forward(&self) -> bool {
        self.forward()
    }

    fn filter(&self) -> Option<FilterType> {
        self.filter()
    }

    fn delivery_timeout(&self) -> Option<Duration> {
        self.delivery_timeout()
    }

    fn new_group_request(&self) -> Option<u64> {
        self.new_group_request()
    }

    fn may_widen(&self) -> bool {
        self.may_widen()
    }

    fn ok(&self, largest: Option<Location>) -> UpdateAnswer {
        self.ok(largest)
    }
}
