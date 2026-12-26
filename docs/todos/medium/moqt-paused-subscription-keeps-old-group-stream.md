# [S] End the abandoned group's stream when a later group starts during a pause

Next: in `queue_sends` (`crates/moqt/src/modules/moqt/domains/original_publisher.rs:1290`), tell a paused outlet the group id, and reset its abandoned stream once a later group starts.

## Goal

A subscriber's group stream ends once the track has moved on. Today a subscription in Forward State 0 keeps it open, neither FIN nor reset, until it is resumed or ended.
Found by reading.

## Plan

`moqt-end-group-forward-0-outlets.md` changes the same outlets: do them together if both are open.
