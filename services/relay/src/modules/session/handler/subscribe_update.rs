use moqt::{
    fetch::Fill,
    object::Location,
    subscribe::{FilterType, RangeFilterUpdate, UpdateAnswer},
};

pub(crate) trait SubscribeUpdateHandler: 'static + Send + Sync {
    fn request_id(&self) -> u64;
    fn subscription_request_id(&self) -> u64;
    fn subscriber_priority(&self) -> u8;
    fn forward(&self) -> bool;
    fn filter(&self) -> Option<FilterType>;
    fn new_group_request(&self) -> Option<u64>;
    fn may_widen(&self) -> bool;
    fn range_filter_update(&self) -> &RangeFilterUpdate;
    fn ok(&self, largest: Option<Location>) -> UpdateAnswer;
    /// The fill the accepted update asks for.
    fn fill(&self, largest: Option<Location>) -> Option<Fill>;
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

    fn new_group_request(&self) -> Option<u64> {
        self.new_group_request()
    }

    fn may_widen(&self) -> bool {
        self.may_widen()
    }

    fn range_filter_update(&self) -> &RangeFilterUpdate {
        self.range_filter_update()
    }

    fn ok(&self, largest: Option<Location>) -> UpdateAnswer {
        self.ok(largest)
    }

    fn fill(&self, largest: Option<Location>) -> Option<Fill> {
        self.fill(largest)
    }
}
