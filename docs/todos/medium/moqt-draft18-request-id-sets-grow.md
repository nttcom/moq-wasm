# [S] Bound the sets of ended and received Request IDs

Next: replace `peer_request_ids` and `delivered` in `crates/moqt/src/modules/moqt/version/draft18.rs:197` with a set that folds consecutive IDs into one watermark.

## Goal

A long-lived connection holds bounded state per finished request. Today three sets gain an entry per request and nothing removes it:

- draft-18: `peer_request_ids` (`accept_peer_request_id`) and `delivered` (`mark_delivered`).
- both drafts: `Connection::ended_subscriptions` (`end_subscription`), one per subscription this side received.

## Plan

- Keep what reads the draft-18 sets: duplicate rejection, `next_peer_request_id`, and `wait_joining_request`. IDs can arrive out of order, so keep the gaps above the watermark; a peer that skips IDs can still grow those, so decide on a cap.
- `delivered` gets no entry for a request `accept_request` refuses early (`refused_track`, or `wait_for_subscription` returning `None`). A watermark would stop at such an ID, so mark those IDs settled too.
- `ended_subscriptions` holds this side's IDs of SUBSCRIBE and the peer's of PUBLISH, with gaps for every other request kind, so a watermark does not fit: remove an entry once nothing can ask about its subscription.
