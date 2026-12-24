# [S] Find why closing a broadcast can hang after its relay was stalled

Next: repeat `sdk/python/tests/test_media_source.py:1060` under CPU load and dump the tasks when `LocalBroadcast.__aexit__` does not return.

## Goal

`test_a_rendition_push_its_full_queue_drops_reports_it_was_not_taken` hit the 120 s timeout in CI `pytest (lowest)` on 2026-12-24 (job 159388197909), inside `create_broadcast`'s exit after the relay was `SIGSTOP`ped and continued; the relay then did not stop within 30 s.
The close returns, or raises, once the relay answers again.
