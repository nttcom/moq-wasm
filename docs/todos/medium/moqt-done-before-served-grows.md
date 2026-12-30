# [S] Stop `done_before_served` growing with every ended subscription

Next: decide which PUBLISH_DONE can precede `serve`, at `crates/moqt/src/modules/moqt/domains/connection.rs` `publish_done_told`.

## Goal

A session that follows GOAWAY records a PUBLISH_DONE only while a later `serve` of that request is possible, shown by a test that the set is empty after this side's own subscription ends.
Today every request missing from `served`, this side's SUBSCRIBEs included, enters `done_before_served`, and nothing removes it until the connection closes.

## Plan

Open: only an unanswered peer PUBLISH seems to need the record (`publish_handler.rs` calls `serve` when it answers).
