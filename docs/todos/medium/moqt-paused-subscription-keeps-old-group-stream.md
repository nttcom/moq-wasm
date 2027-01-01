# [S] End the stream of a group a paused subscription was withheld an object of

Next: find a way to end the stream `leave_group` abandons (`crates/moqt/src/modules/moqt/domains/track_writer.rs`) that keeps what was sent on it.

## Goal

A subscriber's group stream ends once the track has moved on. A group that had an object withheld in Forward State 0 keeps its stream open, neither FIN nor reset, until the subscription resumes or ends. Found by reading.

## Plan

- A reset once a later group starts loses objects: what the peer has not read yet is discarded with the reset.
- A FIN would say the group is complete.
- `moqt-end-group-forward-0-outlets.md` changes the same outlets: do them together if both are open.
