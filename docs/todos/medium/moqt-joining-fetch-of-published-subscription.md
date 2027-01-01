# [S] Serve a draft-18 Joining FETCH of a subscription PUBLISH started

Next: let `fetch_target` in `crates/moqt/src/modules/moqt/domains/original_publisher.rs` pass a `Subscription::PublisherInitiated` on draft-18, with the Largest Location the PUBLISH carried.

## Goal

A subscriber that accepted a PUBLISH can fetch the groups before it. draft-18 §5.1 saves the Largest Location of a PUBLISH as the Joining Location; `OriginalPublisher` answers INVALID_JOINING_REQUEST_ID.
