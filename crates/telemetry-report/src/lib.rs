mod log_record;
mod native;
mod scope;
mod span_record;

pub use log_record::log_record;
pub use native::{now_ms, random_u64};
pub use scope::{Scoped, carry_scope, current_scope, in_scope, new_token_scope, scoped, token_of};
pub use span_record::{SpanRecordLayer, continue_trace_from_traceparent, current_traceparent};
pub use telemetry::client_report::ClientSpan;
