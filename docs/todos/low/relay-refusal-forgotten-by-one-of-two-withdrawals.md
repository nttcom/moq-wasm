# [S] Keep a refusal while the session still publishes the namespace

Next: in `record_withdrawn` (`services/relay/src/modules/namespace_registry/namespace_state.rs`, `forget_one` at line 714), keep a `Declined` record while another publication remains; update `namespace_announcements.qnt`.

## Goal

A subscriber that refused a namespace is not offered it again until something new is published. One publisher session with two PUBLISH_NAMESPACE requests that withdraws one forgets the refusal, so a later decision can announce it again.
The model allows this (`record`, `Withdrawal`); found by reading.
