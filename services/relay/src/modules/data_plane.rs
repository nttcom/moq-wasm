use std::time::Duration;

pub(crate) mod cache;
pub(crate) mod egress;
pub(crate) mod ingress;
#[cfg(test)]
pub(crate) mod tests;

/// How long an ended upstream subscription keeps its ingest reading streams
/// still inbound after PUBLISH_DONE (draft-18 §10.11), and an ended downstream
/// subscription delivers what is cached before its PUBLISH_DONE. `moqt` ends
/// a subscription's data receiver the same period after PUBLISH_DONE, so no
/// stream can arrive later.
pub(crate) const PUBLISH_DONE_GRACE_PERIOD: Duration = Duration::from_secs(10);
