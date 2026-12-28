# [XS] Do not count a carried SUBSCRIBE dropped mid-write as abandoned

Next: mark the request uncounted before it is written, not after `send_subscribe_request` returns (`crates/moqt/src/modules/moqt/domains/subscriber/subscribe.rs:341`).

## Goal

Subscriptions the previous server ends during a move never close the new session. One whose SUBSCRIBE is still being written when dropped counts towards the 100 abandoned requests (`RequestWrite::Sent`, `crates/moqt/src/modules/moqt/version/draft14.rs:375`) until the peer answers.
Found by reading.
