use std::time::Duration;

pub mod control_message_type;
pub mod key_value_pair;
pub mod messages;
pub mod util;

/// The whole milliseconds a time parameter carries on the wire, saturating at
/// `u64::MAX`.
pub(crate) fn wire_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
