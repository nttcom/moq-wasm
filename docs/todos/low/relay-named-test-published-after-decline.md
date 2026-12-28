# [XS] Name a test for the still-published guard of PublishedAfterDecline

Next: add to `namespace_state/tests.rs`: refuse, unpublish, then decide the follow-up and expect `NotWanted` (guard at `services/relay/src/modules/namespace_registry/namespace_state.rs:590`).

## Goal

Removing `announces_to` from that arm fails a test that says why. Today only the random `model_equivalence.rs` property covers it (read, not tried).
