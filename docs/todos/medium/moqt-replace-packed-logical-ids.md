# [M] Replace 56-bit packed `(generation, wire_id)` logical IDs in `Connection`

Next: inspect every caller of `logical_id`, `generation_of`, and `wire_part` from `crates/moqt/src/modules/moqt/domains/connection.rs:55-67` (starting with `SessionContext::register_data_receiver` at `session_context.rs:654` and `connection_of` at `session_context.rs:396`).

## Goal

Peer-chosen Track Aliases and Request IDs up to 2^62 - 1 (draft-14) or `u64::MAX` (draft-18 §10.1, §11.1) never corrupt generation routing or collide in `receiver_map`, and sessions survive more than 255 migrations.
Today `(generation << 56) | wire_id` clobbers the top 8 bits of any peer ID `>= 2^56` (also making `generation_of` non-zero on generation 0 so `connection_of` returns `None`), and wraps `generation` back to 0 at 256 (`migration_task.rs:304`, `256u64 << 56 == 0`).

## Plan

Open: key internal session maps by `(u64, u64)` `(generation, wire_id)` or allocate dense monotonic logical IDs mapped back to `(generation, wire_id)` on `SessionContext`, preserving the public `u64` request ID / track alias getters.
