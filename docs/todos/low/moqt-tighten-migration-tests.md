# [XS] Tighten two moqt tests

Next: accept only the draft-18 closed-stream error at `crates/moqt/src/modules/moqt/domains/original_publisher.rs:1587`.

## Goal

`late_publish_ok` drops every `ok` error on both drafts. `clearing_a_cancelled_migration_frees_the_slot_and_forgets_ended_publishes` (`domains/session_context.rs:1019`) does not check that the non-matching `clear_migrating` keeps the ended PUBLISH.
