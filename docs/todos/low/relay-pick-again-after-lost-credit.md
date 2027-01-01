# [M] Let a waiting open reset another stream when the credit it freed was lost

Next: turn the violations of `egress_stream_credit_without_pick_again` and `_without_closed_pick` (`docs/architecture/relay/models/egress_stream_credit.qnt`) into tests of `PreemptibleStreams` whose opens share one credit queue.

## Goal

An open resets one lower-priority stream and then only waits. It keeps waiting, up to its timeout, when a higher open takes the returned credit, or when the stream it picked was already closed and its credit already used.
Both were reproduced on `GroupSender` (2026-12-31).

## Plan

`FIX_PICK_AGAIN` and `FIX_CLOSED_PICK` in the model: pick again once another open got a stream after the pick.
