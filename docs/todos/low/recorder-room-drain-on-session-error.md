# [XS] Stop the participant recordings when a room announcement cannot be answered

Next: in `follow_members` (`services/recorder/src/room_recording.rs`), set `failure` and `break` where `receive_event` or an announcement's `ok`/`error` fails, instead of `?`.

## Goal

A room recording that loses its session there still finishes each participant's files and archives: today the early return drops the `JoinSet`, which aborts their tasks.
