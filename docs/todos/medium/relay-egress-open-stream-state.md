# [M] Hold the state of an open egress stream in one `Option<OpenStream>`

Next: gather `sender`, `stream_priority`, `last_deadline` and `task.preemptible` in `send_stream` (`services/relay/src/modules/data_plane/egress/group_sender.rs:794`).

## Goal

Dropping the stream drops all of its state, so none of it reaches the next stream of the subgroup.
Today the `Held` (`group_sender.rs:932`) and unencodable-object (`group_sender.rs:1077`) paths keep `last_deadline`, so a next stream that finishes with no object written is reset at once. Reproduced for `Held` (2026-12-30): a FIN is replaced by a reset, no object is lost.
