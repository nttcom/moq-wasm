# [S] Stop the recorder ERROR log assertions from flaking

Next: reproduce by running `cargo test -p recorder` in a loop; `ErrorLogs::capture` is at `services/recorder/src/test_support.rs:1412`.

## Goal

`transcribe_job::tests::a_failed_asr_request_writes_no_transcript_and_a_failed_state` always sees `transcription failed`. On 2026-12-25 it captured no log in 2 of 16 full runs on Linux.

## Plan

Unconfirmed cause: `tracing` caches whether a callsite is enabled for all threads, while `capture` installs a subscriber for one thread only.
