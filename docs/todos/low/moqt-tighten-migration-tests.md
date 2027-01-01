# [XS] Check that a non-matching clear_migrating keeps the ended PUBLISH

Next: assert it in `clearing_a_cancelled_migration_frees_the_slot_and_forgets_ended_publishes` (`crates/moqt/src/modules/moqt/domains/session_context.rs`).

## Goal

The test fails when `clear_migrating` of a connection that is not in the slot forgets the ended PUBLISHes; today it checks only the slot.
