#[derive(Debug, Clone, PartialEq)]
pub struct FetchCancel {
    pub request_id: u64,
}

impl FetchCancel {
    pub fn new(request_id: u64) -> Self {
        Self { request_id }
    }
}
