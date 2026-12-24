# [S] Deliver a superseded subgroup run before resetting its stream

Next: confirm with a slow subscriber that the reset at `services/relay/src/modules/data_plane/egress/group_sender.rs:1012` drops written but unsent Objects.

## Goal

A subscriber receives the Objects of a reopened subgroup's older runs: each is written and then reset at once, and quinn's reset discards data not yet sent.
