# [S] Bound the set of ended subscriptions of a connection

Next: remove an entry of `Connection::ended_subscriptions` (`crates/moqt/src/modules/moqt/domains/connection.rs:86`) once nothing can ask about its subscription.

## Goal

A long-lived connection holds bounded state per finished subscription. Today both drafts add one entry per subscription this side received, and nothing removes it.

## Plan

The set holds this side's IDs of SUBSCRIBE and the peer's of PUBLISH, with gaps for every other request kind, so a watermark does not fit. Its readers include a held `Subscription` and a session that follows GOAWAY.
